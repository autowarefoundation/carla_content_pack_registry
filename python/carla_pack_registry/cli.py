"""`carla-pack` command line interface: argument parsing, prompts and output only.
The work (GitHub access check, downloads, verification, installation, uploads) is done
by the Rust core in carla_pack_registry._core."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Callable

from . import _core
from ._core import CarlaPackError, Client
from .deploy import deploy_pack
from .publish import publish


class CliError(Exception):
    """User-facing error with a message only."""


# --------------------------------------------------------------------------- helpers


def _client(args: argparse.Namespace) -> Client:
    return Client(repos=args.repo_list or None, offline=True if args.offline else None)


def _out(args: argparse.Namespace, data: Any, human: Callable[[], None]) -> None:
    if args.json:
        print(json.dumps(data, indent=2, ensure_ascii=False, default=str))
    else:
        human()


def _table(rows: list[list[str]], header: list[str], empty: str) -> None:
    if not rows:
        print(empty)
        return
    widths = [max(len(str(r[i])) for r in [header, *rows]) for i in range(len(header))]
    for r in [header, *rows]:
        print("  ".join(str(c).ljust(w) for c, w in zip(r, widths)).rstrip())


def _size(n: int) -> str:
    size = float(n)
    for unit in ("B", "KiB", "MiB"):
        if size < 1024:
            return f"{n} B" if unit == "B" else f"{size:.1f} {unit}"
        size /= 1024
    return f"{size:.1f} GiB"


def _filters(args: argparse.Namespace) -> dict[str, Any]:
    return {"base_release": args.base_release, "platform": args.platform, "sha256": args.sha256}


def _release(client: Client, args: argparse.Namespace) -> dict[str, Any]:
    """`target` is OWNER/REPO/PACK[@VERSION], a CARLA map name with --map, or a vehicle
    blueprint id with --vehicle."""
    if getattr(args, "map", False) and getattr(args, "vehicle", False):
        raise CliError("--map and --vehicle cannot be used together")
    if getattr(args, "vehicle", False):
        return client.find_vehicle(args.target, **_filters(args))
    if getattr(args, "map", False):
        return client.find_map(args.target, **_filters(args))
    return client.resolve(args.target, **_filters(args))


def _carla_client(address: str) -> Any:
    try:
        import typesafe_carla.carla as carla  # type: ignore[import-not-found]
    except ImportError:
        try:
            import carla  # type: ignore[import-not-found,no-redef]
        except ImportError:
            raise CliError("--mount needs the CARLA Python API (typesafe-carla or your package's carla wheel)") from None
    host, sep, port = address.rpartition(":")
    if not sep:
        host, port = address, "2000"
    c = carla.Client(host, int(port))
    c.set_timeout(60.0)
    return c


# --------------------------------------------------------------------------- auth


def cmd_login(args: argparse.Namespace) -> int:
    if args.with_token:
        token = sys.stdin.readline().strip()
        if not token:
            raise CliError("no token on standard input")
    else:
        client_id = args.client_id or os.environ.get("CARLA_PACK_GITHUB_CLIENT_ID")
        if not client_id:
            raise CliError(
                "device login needs the client ID of a GitHub App or OAuth App (--client-id or "
                "CARLA_PACK_GITHUB_CLIENT_ID); otherwise use `gh auth login` (carla-pack uses its token) or "
                "`carla-pack login --with-token < token.txt`"
            )
        token = _core.device_login(
            client_id,
            args.scope,
            lambda uri, code: print(f"Open {uri} and enter the code: {code}", flush=True),
        )
    user = Client(token=token).whoami()
    _core.save_login(token, user["login"])
    print(f"Logged in to GitHub as {user['login']}")
    return 0


def cmd_logout(args: argparse.Namespace) -> int:
    print("Removed the saved token" if _core.remove_login() else "No saved token")
    return 0


def cmd_whoami(args: argparse.Namespace) -> int:
    client = _client(args)
    if client.token_source is None:
        raise CliError("no GitHub token: run `carla-pack login`, `gh auth login`, or set GH_TOKEN")
    user = client.whoami()
    data = {"login": user["login"], "id": user["id"], "token_source": client.token_source, "repos": client.repos}
    _out(args, data, lambda: print(f"{user['login']} (GitHub id {user['id']}, token from {client.token_source})"))
    return 0


# --------------------------------------------------------------------------- Google Drive (rclone)


def cmd_drive_login(args: argparse.Namespace) -> int:
    binary, default_remote, service_account = _core.rclone_settings()
    remote = args.remote.rstrip(":") if args.remote else default_remote
    if service_account and not args.remote:
        print(f"note: CARLA_PACK_RCLONE_SERVICE_ACCOUNT_FILE is set, so carla-pack reads Drive as {service_account}, "
              "not through this remote", file=sys.stderr)
    scope = "drive" if args.write else "drive.readonly"
    options = [f"scope={scope}"]
    client_id = args.client_id or os.environ.get("CARLA_PACK_DRIVE_CLIENT_ID")
    client_secret = args.client_secret or os.environ.get("CARLA_PACK_DRIVE_CLIENT_SECRET")
    if client_id:
        options.append(f"client_id={client_id}")
    if client_secret:
        options.append(f"client_secret={client_secret}")
    if args.token_stdin:
        token = sys.stdin.read().strip()
        if not token.startswith("{"):
            raise CliError("expected the token JSON `rclone authorize drive` printed, on standard input")
        options.append(f"token={token}")
    elif args.headless:
        options.append("config_is_local=false")
    # rclone asks in the browser (or, headless, for the `rclone authorize` output) itself.
    try:
        done = subprocess.run([binary, "config", "create", remote, "drive", *options], check=False)
    except FileNotFoundError:
        raise CliError(
            f"rclone was not found ({binary}): install it (https://rclone.org/install/) or set CARLA_PACK_RCLONE"
        ) from None
    if done.returncode != 0:
        raise CliError(f"`rclone config create {remote} drive` failed (exit {done.returncode})")
    print(f"rclone remote {remote} is set up for Google Drive (scope {scope}).")
    if remote != default_remote:
        print(f"carla-pack reads through {default_remote}: set CARLA_PACK_RCLONE_REMOTE={remote} to use this one.")
    return 0


# --------------------------------------------------------------------------- repositories


def cmd_repo_add(args: argparse.Namespace) -> int:
    for repo in args.repos:
        if args.check:
            Client(repos=[]).list_packs(repo)  # fails unless the manifest is readable
        print(f"added {repo}" if _core.add_repo(repo) else f"{repo} is already listed")
    return 0


def cmd_repo_rm(args: argparse.Namespace) -> int:
    for repo in args.repos:
        print(f"removed {repo}" if _core.remove_repo(repo) else f"{repo} was not listed")
    return 0


def cmd_repo_ls(args: argparse.Namespace) -> int:
    repos = Client().repos
    env = bool(os.environ.get("CARLA_PACK_REPOS", "").strip())
    _out(args, repos, lambda: [print(r) for r in repos] if repos else print("(none: carla-pack repo add OWNER/REPO)"))
    if env and not args.json:
        print("(from CARLA_PACK_REPOS)", file=sys.stderr)
    return 0


# --------------------------------------------------------------------------- packs


def cmd_ls(args: argparse.Namespace) -> int:
    client = _client(args)
    repos = [args.repo] if args.repo else client.repos
    if not repos:
        raise CliError("no pack repositories: pass OWNER/REPO, run `carla-pack repo add`, or set CARLA_PACK_REPOS")
    releases: list[dict[str, Any]] = []
    errors: list[str] = []
    for repo in repos:
        try:
            releases.extend(client.list_packs(repo))
        except CarlaPackError as e:
            if args.repo:
                raise
            errors.append(f"{repo}: {e.args[0]}")

    def human() -> None:
        _table(
            [
                [
                    r["ref"],
                    r["base_release"],
                    r["platform"],
                    _size(r["size"]),
                    ", ".join(r["maps"]) + (" (yanked)" if r.get("yanked") else ""),
                ]
                + ([_format_names(r)] if args.formats else [])
                + ([", ".join(r.get("vehicles", [])) or "-"] if args.vehicles else [])
                for r in releases
            ],
            ["PACK", "BASE RELEASE", "PLATFORM", "SIZE", "MAPS"]
            + (["FORMATS"] if args.formats else [])
            + (["VEHICLES"] if args.vehicles else []),
            "(no packs)",
        )
        for e in errors:
            print(f"warning: {e}", file=sys.stderr)

    _out(args, releases, human)
    return 0


def cmd_find(args: argparse.Namespace) -> int:
    if args.vehicle:
        if args.format or args.assets:
            raise CliError("--format and --assets search maps, not vehicles")
        r = _client(args).find_vehicle(args.name, **_filters(args))
    else:
        r = _client(args).find_map(args.name, **_filters(args), format=args.format, assets=args.assets)
    _out(args, r, lambda: print(f"{r['ref']}  ({r['base_release']}, {r['platform']}, {_size(r['size'])})"))
    return 0


def _format_names(release: dict[str, Any]) -> str:
    names = sorted({f for formats in release.get("formats", {}).values() for f in formats})
    return ", ".join(names) or "-"


def _local_pack(target: str) -> Path | None:
    """`target` as a pack on disk: a pack folder or a pack tarball."""
    path = Path(target)
    if path.is_dir() and (path / "carla-pack.json").is_file():
        return path
    if path.is_file() and target.endswith((".tar.gz", ".tgz")):
        return path
    return None


def _pack_formats(args: argparse.Namespace) -> tuple[dict[str, Any], Any]:
    """The target's formats, and the pack folder or release they are in."""
    local = _local_pack(args.target)
    if local is not None:
        return _core.map_formats(local), local
    client = _client(args)
    release = _release(client, args)
    return client.formats(release), release


def cmd_formats(args: argparse.Namespace) -> int:
    formats, _ = _pack_formats(args)
    rows = [
        [name, kind, entry["type"], entry["origin"], entry["path"]]
        for name, of_map in formats.items()
        for kind, entry in of_map.items()
        if args.map_name in (None, name)
    ]
    _out(args, formats, lambda: _table(rows, ["MAP", "FORMAT", "TYPE", "FROM", "PATH"], "(no map data)"))
    return 0


def cmd_vehicles(args: argparse.Namespace) -> int:
    local = _local_pack(args.target)
    if local is not None:
        vehicles = _core.pack_vehicles(local)
    else:
        client = _client(args)
        vehicles = client.vehicles(_release(client, args))
    rows = [[v["id"], v.get("base_type") or "-", str(v.get("number_of_wheels") or "-"), v.get("class") or "-"]
            for v in vehicles]
    _out(args, vehicles, lambda: _table(rows, ["BLUEPRINT", "TYPE", "WHEELS", "CLASS"], "(no vehicles)"))
    return 0


def cmd_data(args: argparse.Namespace) -> int:
    local = _local_pack(args.target)
    client = None if local is not None else _client(args)
    release = None if client is None else _release(client, args)
    map_name = args.map_name or (args.target if args.map else None)
    if map_name is None:
        formats = _core.map_formats(local) if local is not None else client.formats(release)
        if len(formats) != 1:
            raise CliError("the pack has maps %s: say which with --map-name" % (", ".join(formats) or "-"))
        map_name = next(iter(formats))
    if local is not None:
        if local.is_file():
            raise CliError("a tarball is not unpacked here: pass its pack folder, or a repository reference")
        path = _core.map_data(local, map_name, args.format, args.file)
    else:
        path = client.map_data(release, map_name, args.format, args.file)
    data = {"map": map_name, "format": args.format, "file": args.file, "path": str(path)}
    _out(args, data, lambda: print(path))
    return 0


def cmd_pull(args: argparse.Namespace) -> int:
    client = _client(args)
    release = _release(client, args)
    cached = client.fetch(release)
    out_dir = Path(args.output)
    out_dir.mkdir(parents=True, exist_ok=True)
    dest = out_dir / Path(release["key"]).name
    shutil.copyfile(cached, dest)
    data = {**release, "path": str(dest)}
    _out(args, data, lambda: print(f"{release['ref']} -> {dest} ({_size(release['size'])}, sha256 verified)"))
    return 0


def cmd_install(args: argparse.Namespace) -> int:
    client = _client(args)
    release = _release(client, args)
    pack = deploy_pack(
        release,
        args.packs_dir,
        carla_client=_carla_client(args.mount) if args.mount else None,
        base_release=args.base_release,
        force=args.force,
        client=client,
    )

    def human() -> None:
        verb = "already installed" if pack["already_installed"] else "installed"
        print(f"{verb}: {release['ref']} ({pack['base_release']}) -> {pack['path']}")
        print(f"  maps: {', '.join(pack['maps']) or '-'}")
        if pack.get("vehicles"):
            print(f"  vehicles: {', '.join(pack['vehicles'])}")
        if pack["mounted"]:
            print(f"  mounted on {args.mount}")
        else:
            print(f"  not mounted: use --mount HOST[:PORT] or client.mount_content_pack({str(pack['path'])!r})")

    _out(args, {**pack, "ref": release["ref"], "sha256": release["sha256"]}, human)
    return 0


def cmd_credentials(args: argparse.Namespace) -> int:
    s = _client(args).credentials_status(args.repo)

    def human() -> None:
        print(f"{s['repo']}: {s['storage']} ({s['mode']})")
        if s.get("read_as"):
            print(f"  read as    : {s['read_as']} (it can read the storage)")
        if s.get("access_key_id"):
            print(f"  access key : {s['access_key_id']}")
            print(f"  expires at : {s.get('expires_at') or 'never (long-lived key)'}")

    _out(args, s, human)
    return 0


def cmd_publish(args: argparse.Namespace) -> int:
    entry = publish(
        args.manifest,
        args.tarball,
        key=args.key,
        upload=not args.no_upload,
        overwrite=args.overwrite,
        description=args.description,
        part_size=args.part_size_mib * 1024 * 1024,
    )

    def human() -> None:
        done = "added" if args.no_upload else "uploaded and added"
        print(f"{done}: {entry['name']} {entry['version']} ({entry['base_release']}, {entry['platform']})")
        print(f"  key    : {entry['key']}")
        print(f"  sha256 : {entry['sha256']}")
        print(f"  maps   : {', '.join(entry['maps']) or '-'}")
        print(f"  vehicles: {', '.join(entry.get('vehicles', [])) or '-'}")
        print(f"\nCommit and push {args.manifest} to publish it.")

    _out(args, entry, human)
    return 0


# --------------------------------------------------------------------------- parser


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="carla-pack",
        description="Download CARLA content packs from GitHub-gated S3-compatible storage.",
    )
    p.add_argument("--version", action="version", version=f"carla-pack {_core.__version__}")
    p.add_argument("--json", action="store_true", help="machine-readable output")
    p.add_argument(
        "--offline", action="store_true",
        help="use only the packs already in the cache; never contact GitHub or the storage (CARLA_PACK_OFFLINE)",
    )
    p.add_argument(
        "--repo",
        dest="repo_list",
        action="append",
        metavar="OWNER/REPO",
        help="search this pack repository (repeatable; default: CARLA_PACK_REPOS or `carla-pack repo add`)",
    )
    # The same options after the subcommand; SUPPRESS keeps a value given before it.
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--json", action="store_true", default=argparse.SUPPRESS, help="machine-readable output")
    common.add_argument(
        "--offline", action="store_true", default=argparse.SUPPRESS, help="use only the packs already in the cache"
    )
    common.add_argument(
        "--repo", dest="repo_list", action="append", metavar="OWNER/REPO", default=argparse.SUPPRESS,
        help="search this pack repository (repeatable)",
    )
    sub = p.add_subparsers(dest="command", required=True)

    def add(name: str, help: str, func: Callable[[argparse.Namespace], int], parent: Any = sub) -> Any:
        s = parent.add_parser(name, help=help, description=help, parents=[common])
        s.set_defaults(func=func)
        return s

    def selection(s: Any, map_target: bool = True) -> None:
        if map_target:
            s.add_argument(
                "target",
                help="OWNER/REPO/PACK[@VERSION], a CARLA map name with --map, or a vehicle blueprint id with --vehicle",
            )
            s.add_argument("--map", action="store_true", help="TARGET is a map name: use the newest pack providing it")
            s.add_argument(
                "--vehicle", action="store_true",
                help="TARGET is a vehicle blueprint id (vehicle.<make>.<model>): use the newest pack adding it",
            )
        s.add_argument("--base-release", help="only packs built for this CARLA base release (e.g. carla-0.10.0-Linux)")
        s.add_argument("--platform", help="only packs for this platform (e.g. Linux)")
        s.add_argument("--sha256", help="only this exact artifact (as pinned in a lock file)")

    s = add("login", "save a GitHub token (device login, or --with-token from stdin)", cmd_login)
    s.add_argument("--with-token", action="store_true", help="read a token (e.g. a fine-grained PAT) from stdin")
    s.add_argument("--client-id", help="GitHub App / OAuth App client ID (default CARLA_PACK_GITHUB_CLIENT_ID)")
    s.add_argument("--scope", default="", help='OAuth App scope (GitHub Apps ignore it; an OAuth App needs "repo")')
    add("logout", "forget the saved token", cmd_logout)
    add("whoami", "show the GitHub user and where the token comes from", cmd_whoami)

    drive = add("drive", "Google Drive storage, read through rclone", lambda a: (drive.print_help(), 0)[1])
    dsub = drive.add_subparsers(dest="drive_command")
    s = add("login", "set up the rclone remote carla-pack reads Google Drive with (your Google account)",
            cmd_drive_login, dsub)
    s.add_argument("--remote", help="the rclone remote to create (default CARLA_PACK_RCLONE_REMOTE or carla-pack-gdrive)")
    s.add_argument("--write", action="store_true", help="full Drive access, to publish packs (default: read-only)")
    s.add_argument("--client-id", help="your Workspace's OAuth client ID (default CARLA_PACK_DRIVE_CLIENT_ID)")
    s.add_argument("--client-secret", help="its client secret (default CARLA_PACK_DRIVE_CLIENT_SECRET)")
    s.add_argument("--headless", action="store_true",
                   help="no browser here: rclone asks for the output of `rclone authorize drive` run elsewhere")
    s.add_argument("--token-stdin", action="store_true",
                   help="read the token JSON `rclone authorize drive` printed on another machine from stdin")

    repo = add("repo", "pack repositories searched by map name", lambda a: (repo.print_help(), 0)[1])
    rsub = repo.add_subparsers(dest="repo_command")
    s = add("add", "add pack repositories", cmd_repo_add, rsub)
    s.add_argument("repos", nargs="+", metavar="OWNER/REPO")
    s.add_argument("--no-check", dest="check", action="store_false", help="add without reading its manifest")
    s = add("rm", "remove pack repositories", cmd_repo_rm, rsub)
    s.add_argument("repos", nargs="+", metavar="OWNER/REPO")
    add("ls", "list the pack repositories", cmd_repo_ls, rsub)

    s = add("ls", "list the packs of a repository (default: every listed repository)", cmd_ls)
    s.add_argument("repo", nargs="?", metavar="OWNER/REPO")
    s.add_argument("--formats", action="store_true", help="also show the map data formats each release is indexed by")
    s.add_argument("--vehicles", action="store_true", help="also show the vehicle blueprints each release adds")
    s = add("find", "which pack provides a CARLA map (or, with --vehicle, a vehicle blueprint)", cmd_find)
    s.add_argument("name", help="a CARLA map name, or a vehicle blueprint id (vehicle.<make>.<model>) with --vehicle")
    s.add_argument("--vehicle", action="store_true", help="NAME is a vehicle blueprint id")
    selection(s, map_target=False)
    s.add_argument("--format", help="only packs carrying the map in this data format (lanelet2, autoware, sumo, ...)")
    s.add_argument(
        "--assets", action="store_true",
        help="also match maps a pack names in its asset file only (roadgen_asset.json), not as a CARLA level",
    )
    s = add("formats", "list a pack's map data by format (OpenDRIVE, and its asset file's)", cmd_formats)
    s.add_argument("target", help="OWNER/REPO/PACK[@VERSION], a map name with --map, or a pack folder or tarball")
    s.add_argument("--map", action="store_true", help="TARGET is a map name: use the newest pack providing it")
    s.add_argument("--map-name", help="only this map of the pack")
    selection(s, map_target=False)
    s = add("vehicles", "list the vehicle blueprints a pack adds (its Content/Config/Vehicles.json)", cmd_vehicles)
    s.add_argument(
        "target",
        help="OWNER/REPO/PACK[@VERSION], a map name with --map, a vehicle blueprint id with --vehicle, "
        "or a pack folder or tarball",
    )
    s.add_argument("--map", action="store_true", help="TARGET is a map name: use the newest pack providing it")
    s.add_argument("--vehicle", action="store_true", help="TARGET is a vehicle blueprint id: use the newest pack adding it")
    selection(s, map_target=False)
    s = add("data", "print the local path of a map in a data format (the pack is fetched and unpacked in the cache)", cmd_data)
    s.add_argument("target", help="OWNER/REPO/PACK[@VERSION], a map name with --map, or a pack folder")
    s.add_argument("--map", action="store_true", help="TARGET is a map name: use the newest pack providing it")
    s.add_argument("--format", required=True, help="opendrive, lanelet2, autoware, pointcloud, sumo, commonroad, ...")
    s.add_argument("--map-name", help="the pack's map (default: the target with --map, or the pack's only map)")
    s.add_argument("--file", help="one file of a folder format, by role (e.g. autoware's pointcloud_map)")
    selection(s, map_target=False)
    s = add("pull", "download a pack tarball (SHA-256 verified)", cmd_pull)
    selection(s)
    s.add_argument("-o", "--output", default=".", help="directory to write the tarball to")
    s = add("install", "download, verify and install a pack (optionally mount it)", cmd_install)
    selection(s)
    s.add_argument("--packs-dir", required=True, help="the CARLA server's packs folder (readable by the server)")
    s.add_argument("--mount", metavar="HOST[:PORT]", help="mount it on this running CARLA server")
    s.add_argument("-f", "--force", action="store_true", help="replace another installed version (unmounts it)")
    s = add("credentials", "show the storage credentials a repository hands out (no secrets)", cmd_credentials)
    s.add_argument("repo", metavar="OWNER/REPO")

    s = add("publish", "upload a pack and add it to a pack repository's carla-packs.toml", cmd_publish)
    s.add_argument("tarball", help="a pack built by CARLA's Util/ContentPacks/carla_pack.py")
    s.add_argument("--manifest", default="carla-packs.toml", help="carla-packs.toml in a checkout of the pack repository")
    s.add_argument("--key", help="object key below storage.prefix (default: the tarball's file name)")
    s.add_argument("--no-upload", action="store_true", help="only add the entry (you uploaded the file yourself)")
    s.add_argument("--overwrite", action="store_true", help="replace an object already stored under that key")
    s.add_argument("--description")
    s.add_argument(
        "--part-size-mib", type=int, default=64, metavar="MIB",
        help="multipart upload part size (default 64; files up to one part go up in a single PUT)",
    )
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return int(args.func(args) or 0)
    except CliError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    except CarlaPackError as e:
        print(f"error: {e.args[0]}", file=sys.stderr)
        return 130 if e.args[1] == "interrupted" else 1
    except KeyboardInterrupt:
        print("interrupted", file=sys.stderr)
        return 130
