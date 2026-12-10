//! The client: find a pack in a GitHub repository the user can read (or in a public pack
//! repository on the Hugging Face Hub, `hf:OWNER/NAME`), download it from the
//! repository's storage (an S3-compatible bucket, a public Hugging Face repository, or a
//! Google Drive read through rclone), verify it and install it.
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client as Http;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::github::{GitHub, Vended};
use crate::manifest::{
    AccessMode, CredentialMode, Filter, HfStorage, Manifest, PackEntry, PackRef, RcloneStorage, RepoSource, Storage,
    StorageConfig, is_sha256, select, validate_repo,
};
use crate::pack::{self, Expected, InstallOptions, InstalledPack};
use crate::rclone::Rclone;
use crate::s3::Bucket;
use crate::sigv4::{Credentials, hex};
use crate::store::{self, Store, Token};
use crate::time;

/// How often a broken download is resumed (HTTP Range) before giving up.
const DOWNLOAD_RESUMES: u32 = 5;
const RESUME_DELAY: Duration = Duration::from_secs(2);

pub(crate) fn http_client() -> Result<Http> {
    Ok(Http::builder()
        .user_agent(concat!("carla-pack/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .build()?)
}

/// One pack release in one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub repo: String,
    #[serde(flatten)]
    pub pack: PackEntry,
}

impl Release {
    /// `OWNER/REPO/PACK@VERSION`.
    pub fn reference(&self) -> String {
        format!("{}/{}@{}", self.repo, self.pack.name, self.pack.version)
    }

    fn expected(&self) -> Expected<'_> {
        Expected {
            name: &self.pack.name,
            version: &self.pack.version,
            base_release: &self.pack.base_release,
            platform: &self.pack.platform,
        }
    }
}

/// What `credentials_status` reports (never the secrets themselves).
#[derive(Debug, Clone, Serialize)]
pub struct CredentialStatus {
    pub repo: String,
    /// "bucket NAME" or "Hugging Face dataset OWNER/NAME".
    pub storage: String,
    pub mode: AccessMode,
    pub access_key_id: Option<String>,
    pub expires_at: Option<String>,
    /// Who reads the storage, when that is the user's own identity (rclone: the remote
    /// or service account), checked to be able to read it.
    pub read_as: Option<String>,
}

pub struct Client {
    github: GitHub,
    http: Http,
    token_source: Option<&'static str>,
    cache_dir: PathBuf,
    repos: Vec<String>,
    manifests: Mutex<HashMap<String, Manifest>>,
    credentials: Mutex<HashMap<String, Vended>>,
    rclone: Rclone,
    offline: bool,
    hf_endpoint: String,
}

/// Everything a [`Client`] reads from the environment, for embedding and tests.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub token: Option<Token>,
    pub repos: Vec<String>,
    pub github_api: String,
    pub cache_dir: PathBuf,
    /// How rclone storage is read ([`Rclone::from_env`] by default).
    pub rclone: Rclone,
    /// Use only the cache: never contact GitHub or the storage (`CARLA_PACK_OFFLINE`).
    pub offline: bool,
    /// The Hugging Face Hub `hf:` pack repositories are read from ([`crate::hf::default_endpoint`]).
    pub hf_endpoint: String,
}

impl Client {
    /// `token`: explicit GitHub token, else the lookup in [`store::find_token`].
    /// `repos`: repositories searched by map name, else `CARLA_PACK_REPOS` / the saved list.
    /// `offline`: use only the cache, else `CARLA_PACK_OFFLINE`.
    pub fn new(token: Option<String>, repos: Option<Vec<String>>, offline: Option<bool>) -> Result<Self> {
        let saved = Store::load()?;
        let token = match token {
            Some(value) => Some(Token { value, source: "argument" }),
            None => store::find_token(&saved),
        };
        Self::with_options(ClientOptions {
            token,
            repos: repos.unwrap_or_else(|| saved.search_repos()),
            github_api: GitHub::default_api(),
            cache_dir: store::cache_dir()?,
            rclone: Rclone::from_env(),
            offline: offline.unwrap_or_else(store::offline_from_env),
            hf_endpoint: crate::hf::default_endpoint(),
        })
    }

    pub fn with_options(opts: ClientOptions) -> Result<Self> {
        for r in &opts.repos {
            validate_repo(r)?;
        }
        let http = http_client()?;
        Ok(Self {
            github: GitHub::new(&opts.github_api, opts.token.as_ref().map(|t| t.value.clone()), http.clone()),
            http,
            token_source: opts.token.map(|t| t.source),
            cache_dir: opts.cache_dir,
            repos: opts.repos,
            manifests: Mutex::default(),
            credentials: Mutex::default(),
            rclone: opts.rclone,
            offline: opts.offline,
            hf_endpoint: opts.hf_endpoint.trim_end_matches('/').to_string(),
        })
    }

    /// Where the token came from (`GH_TOKEN`, `carla-pack login`, `gh auth token`, ...), `None` when anonymous.
    pub fn token_source(&self) -> Option<&'static str> {
        self.token_source
    }

    pub fn repos(&self) -> &[String] {
        &self.repos
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Whether the client uses only the cache.
    pub fn offline(&self) -> bool {
        self.offline
    }

    fn offline_error(&self, what: &str) -> Error {
        Error::Offline(format!(
            "{what}: carla-pack is offline (CARLA_PACK_OFFLINE), and only the packs already in its cache ({}) can be \
             used; fetch it once online",
            self.cache_dir.display()
        ))
    }

    /// The GitHub user of the token.
    pub fn whoami(&self) -> Result<serde_json::Value> {
        if self.offline {
            return Err(self.offline_error("asking GitHub who the token belongs to"));
        }
        self.github.user()
    }

    /// `carla-packs.toml` of `repo`, read once per client. Fails with `NoAccess` when the
    /// token cannot read the repository: this is the access check. An `hf:` repository is
    /// read anonymously from the Hugging Face Hub (`StorageNoAccess` when it is not there).
    pub fn manifest(&self, repo: &str) -> Result<Manifest> {
        let source = RepoSource::parse(repo)?;
        if self.offline {
            return Err(self.offline_error(&format!("reading the pack list of {repo}")));
        }
        let key = repo.to_ascii_lowercase();
        if let Some(m) = self.manifests.lock().unwrap().get(&key) {
            return Ok(m.clone());
        }
        let m = match source {
            RepoSource::HuggingFace(path) => crate::hf::manifest(&self.http, &self.hf_endpoint, path)?,
            RepoSource::GitHub(_) => self.github.manifest(repo).map_err(|e| match e {
                Error::NoAccess(what) if self.github.has_token() => Error::NoAccess(what),
                Error::NoAccess(what) => {
                    Error::Unauthenticated(format!("{what} is not public and no GitHub token was found"))
                }
                e => e,
            })?,
        };
        self.manifests.lock().unwrap().insert(key, m.clone());
        Ok(m)
    }

    /// Every release `repo` lists, newest first.
    /// Offline, the releases of `repo` in the cache.
    pub fn list_packs(&self, repo: &str) -> Result<Vec<Release>> {
        let mut out: Vec<Release> = if self.offline {
            validate_repo(repo)?;
            self.cached_releases().into_iter().filter(|r| r.repo.eq_ignore_ascii_case(repo)).collect()
        } else {
            let m = self.manifest(repo)?;
            m.packs.into_iter().map(|pack| Release { repo: repo.to_string(), pack }).collect()
        };
        out.sort_by(|a, b| {
            a.pack.name.cmp(&b.pack.name).then(crate::manifest::compare_versions(&b.pack.version, &a.pack.version))
        });
        Ok(out)
    }

    /// The release `reference` names, narrowed by `filter`: the newest version unless the
    /// reference has one. A release pinned by SHA-256 that is in the cache is taken from it
    /// without asking GitHub; offline, only cached releases are considered.
    pub fn resolve(&self, reference: &PackRef, filter: &Filter) -> Result<Release> {
        let named = |r: &Release| {
            r.repo.eq_ignore_ascii_case(&reference.repo)
                && r.pack.name == reference.name
                && reference.version.as_ref().is_none_or(|v| *v == r.pack.version)
                && filter.matches(&r.pack)
        };
        if let Some(r) = self.cached_pinned(filter).filter(|r| named(r)) {
            return Ok(r);
        }
        if self.offline {
            let candidates = self.cached_releases().into_iter().filter(|r| named(r)).collect();
            return select(candidates, |r| &r.pack, &reference.to_string())
                .map_err(|_| self.offline_error(&format!("{reference} is not in the cache")));
        }
        let m = self.manifest(&reference.repo)?;
        let candidates: Vec<&PackEntry> = m
            .packs
            .iter()
            .filter(|p| p.name == reference.name && reference.version.as_ref().is_none_or(|v| *v == p.version))
            .filter(|p| filter.matches(p))
            .collect();
        let pack = select(candidates, |p| *p, &reference.to_string())?.clone();
        Ok(Release { repo: reference.repo.clone(), pack })
    }

    /// The cached release `filter.sha256` pins, if there is one.
    fn cached_pinned(&self, filter: &Filter) -> Option<Release> {
        let sha = filter.sha256.as_deref()?.to_ascii_lowercase();
        is_sha256(&sha).then(|| self.cached_release(&sha)).flatten()
    }

    /// Where the manifest entry of a cached tarball is kept: `blobs/<sha256>.json`.
    fn release_record(&self, sha256: &str) -> PathBuf {
        self.cache_dir.join("blobs").join(format!("{sha256}.json"))
    }

    /// The release a cached (and complete) tarball was fetched as.
    fn cached_release(&self, sha256: &str) -> Option<Release> {
        let release: Release = serde_json::from_slice(&fs::read(self.release_record(sha256)).ok()?).ok()?;
        let complete =
            fs::metadata(self.cached_path(sha256)).is_ok_and(|m| m.is_file() && m.len() == release.pack.size);
        (release.pack.sha256 == sha256 && complete).then_some(release)
    }

    /// Every release in the cache.
    fn cached_releases(&self) -> Vec<Release> {
        let Ok(dir) = fs::read_dir(self.cache_dir.join("blobs")) else { return Vec::new() };
        dir.filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            self.cached_release(name.strip_suffix(".json").filter(|s| is_sha256(s))?)
        })
        .collect()
    }

    /// Records `release` beside its cached tarball, for pinned and offline lookups. Best
    /// effort: a cache that cannot be written to is still a cache.
    fn remember(&self, release: &Release) {
        let path = self.release_record(&release.pack.sha256);
        if path.exists() {
            return;
        }
        let Ok(json) = serde_json::to_vec_pretty(release) else { return };
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        if fs::write(&tmp, json).and_then(|()| fs::rename(&tmp, &path)).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }

    /// The newest release providing the CARLA map `map` in `repos` (default: the client's
    /// search list). Repositories the token cannot read (and `hf:` ones that are not on the
    /// Hub) are skipped; if nothing is found, the error says which ones were.
    pub fn find_map(&self, map: &str, repos: Option<&[String]>, filter: &Filter) -> Result<Release> {
        let short = |m: &str| m.rsplit('/').next().unwrap_or(m).to_string();
        let wanted = short(map);
        let provides = |p: &PackEntry| {
            let named = p.maps.iter().any(|x| short(x) == wanted)
                || (filter.assets && p.formats.keys().any(|x| short(x) == wanted));
            named && filter.matches_map(p, &wanted)
        };
        self.find_providing(&format!("map {wanted}"), repos, filter, provides)
    }

    /// The newest release adding the vehicle blueprint `vehicle` (`vehicle.<make>.<model>`;
    /// `<make>.<model>` and any letter case also work) in `repos` (default: the client's
    /// search list), as the releases' vehicle index names it. Repositories the token cannot
    /// read are skipped; if nothing is found, the error says which ones were.
    pub fn find_vehicle(&self, vehicle: &str, repos: Option<&[String]>, filter: &Filter) -> Result<Release> {
        let wanted = crate::vehicles::blueprint_id_of(vehicle)?;
        let provides = |p: &PackEntry| p.vehicles.contains(&wanted) && filter.matches(p);
        self.find_providing(&format!("vehicle {wanted}"), repos, filter, provides)
    }

    /// The newest release in `repos` (default: the client's search list) that `provides`
    /// accepts: pinned in the cache, among the cached releases offline, or else from the
    /// repositories' manifests.
    fn find_providing(
        &self,
        what: &str,
        repos: Option<&[String]>,
        filter: &Filter,
        provides: impl Fn(&PackEntry) -> bool,
    ) -> Result<Release> {
        let repos = repos.unwrap_or(&self.repos);
        // Offline with no repositories listed, any cached pack will do.
        let searched = |r: &Release| {
            (repos.is_empty() || repos.iter().any(|x| x.eq_ignore_ascii_case(&r.repo))) && provides(&r.pack)
        };
        if let Some(r) = self.cached_pinned(filter).filter(|r| searched(r)) {
            return Ok(r);
        }
        if self.offline {
            let candidates = self.cached_releases().into_iter().filter(|r| searched(r)).collect();
            return select(candidates, |r| &r.pack, what)
                .map_err(|_| self.offline_error(&format!("no cached pack provides {what}")));
        }
        if repos.is_empty() {
            return Err(Error::Usage(
                "no pack repositories to search; run `carla-pack repo add OWNER/REPO` or set CARLA_PACK_REPOS".into(),
            ));
        }
        let mut candidates = Vec::new();
        let mut unreadable = Vec::new();
        for repo in repos {
            let m = match self.manifest(repo) {
                Ok(m) => m,
                Err(e @ (Error::NoAccess(_) | Error::Unauthenticated(_) | Error::StorageNoAccess(_))) => {
                    unreadable.push(format!("{repo} ({})", e.code()));
                    continue;
                }
                Err(e) => return Err(e),
            };
            candidates.extend(m.packs.into_iter().filter(&provides).map(|pack| Release { repo: repo.clone(), pack }));
        }
        select(candidates, |r| &r.pack, what).map_err(|e| match e {
            Error::NotFound(msg) if !unreadable.is_empty() => {
                Error::NotFound(format!("{msg}; not readable: {}", unreadable.join(", ")))
            }
            e => e,
        })
    }

    /// Storage credentials of `repo`, read once per client (and again once they near expiry).
    fn storage_credentials(&self, repo: &str, manifest: &Manifest) -> Result<Option<Credentials>> {
        let Storage::S3(storage) = &manifest.storage else { return Ok(None) };
        if storage.credentials == CredentialMode::Anonymous {
            return Ok(None);
        }
        let key = repo.to_ascii_lowercase();
        if let Some(v) = self.credentials.lock().unwrap().get(&key) {
            if v.expires_at.is_none_or(|t| t > time::now() + 300) {
                return Ok(Some(v.credentials.clone()));
            }
        }
        let vended = self.github.credentials(repo, &storage.credentials_tag)?;
        let creds = vended.credentials.clone();
        self.credentials.lock().unwrap().insert(key, vended);
        Ok(Some(creds))
    }

    pub fn credentials_status(&self, repo: &str) -> Result<CredentialStatus> {
        let m = self.manifest(repo)?;
        let mode = m.storage.credential_mode();
        let mut status = CredentialStatus {
            repo: repo.to_string(),
            storage: m.storage.describe(),
            mode,
            access_key_id: None,
            expires_at: None,
            read_as: None,
        };
        if let Storage::Rclone(storage) = &m.storage {
            self.rclone.check_access(storage)?;
            status.read_as = Some(self.rclone.identity());
        }
        if let Storage::S3(StorageConfig { credentials: CredentialMode::GithubRelease, credentials_tag, .. }) =
            &m.storage
        {
            let v = self.github.credentials(repo, credentials_tag)?;
            status.access_key_id = Some(v.credentials.access_key_id);
            status.expires_at = v.expires_at.map(time::rfc3339);
        }
        Ok(status)
    }

    /// Path of the cached tarball for `sha256` (it may not exist).
    pub fn cached_path(&self, sha256: &str) -> PathBuf {
        self.cache_dir.join("blobs").join(format!("{sha256}.tar.gz"))
    }

    /// Downloads `release` into the cache (unless it is there already) and returns its path.
    /// The SHA-256 and size are checked before the file is moved into place.
    pub fn fetch(&self, release: &Release) -> Result<PathBuf> {
        let dest = self.cached_path(&release.pack.sha256);
        if fs::metadata(&dest).is_ok_and(|m| m.is_file() && m.len() == release.pack.size) {
            self.remember(release);
            return Ok(dest);
        }
        if self.offline {
            return Err(self.offline_error(&format!("{} is not in the cache", release.reference())));
        }
        let manifest = self.manifest(&release.repo)?;
        let creds = self.storage_credentials(&release.repo, &manifest)?;
        let source = Source::new(&manifest.storage, creds.as_ref(), &self.rclone);
        let object_key = manifest.storage.object_key(&release.pack.key);
        let mut res = source.get(&self.http, &object_key)?;

        let dir = dest.parent().expect("blob path has a parent");
        fs::create_dir_all(dir)?;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let part = dir.join(format!(".{}.{}-{nanos}.part", release.pack.sha256, std::process::id()));
        let result = (|| -> Result<()> {
            let mut file = BufWriter::with_capacity(1 << 20, fs::File::create(&part)?);
            let mut hasher = Sha256::new();
            let mut buf = vec![0; 1 << 20];
            let mut total = 0u64;
            let mut resumes = 0;
            loop {
                let error = match res.read(&mut buf) {
                    Ok(0) if total >= release.pack.size => break,
                    Ok(0) => format!("the connection closed after {total} of {} bytes", release.pack.size),
                    Ok(n) => {
                        hasher.update(&buf[..n]);
                        file.write_all(&buf[..n])?;
                        total += n as u64;
                        if total > release.pack.size {
                            break; // reported by the size check below
                        }
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    // A source's typed error (access refused, quota) does not go away by resuming.
                    Err(e) if e.get_ref().is_some_and(|inner| inner.is::<Error>()) => {
                        return Err(*e.into_inner().and_then(|inner| inner.downcast().ok()).expect("checked above"));
                    }
                    Err(e) => e.to_string(),
                };
                // The connection ended early: carry on from where it stopped. The hash covers
                // every byte, so a resumed download is checked like any other.
                if resumes >= DOWNLOAD_RESUMES {
                    return Err(Error::Usage(format!(
                        "downloading {object_key} failed after {resumes} resumed attempts: {error}"
                    )));
                }
                resumes += 1;
                std::thread::sleep(RESUME_DELAY * resumes);
                res = source.get_from(&self.http, &object_key, total)?.ok_or_else(|| {
                    Error::Usage(format!(
                        "downloading {object_key} broke off ({error}) and the storage cannot resume it"
                    ))
                })?;
            }
            file.flush()?;
            let digest = hex(&hasher.finalize());
            if total != release.pack.size || digest != release.pack.sha256 {
                return Err(Error::Integrity(format!(
                    "{object_key} from {} does not match its manifest entry (expected {} bytes, sha256 {}; got {total} \
                     bytes, sha256 {digest}); nothing was installed",
                    release.repo, release.pack.size, release.pack.sha256
                )));
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                fs::rename(&part, &dest)?;
                self.remember(release);
                Ok(dest)
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                Err(e)
            }
        }
    }

    /// `release` fetched, verified and unpacked in the cache (once), for its map data
    /// rather than for a CARLA server: `<cache>/packs/<sha256>/<name>`.
    pub fn unpack(&self, release: &Release) -> Result<PathBuf> {
        let dir = self.cache_dir.join("packs").join(&release.pack.sha256);
        Ok(self.install(release, &dir, &InstallOptions::default())?.path)
    }

    /// Every map's data formats in `release`, read from its tarball (fetched once into
    /// the cache): the standard ones its `carla-pack.json` names and those of its asset
    /// file, if it has one.
    pub fn formats(&self, release: &Release) -> Result<crate::formats::MapFormats> {
        crate::formats::of_tarball(&self.fetch(release)?)
    }

    /// The vehicles `release` adds to the blueprint library (its `Vehicles.json`), read
    /// from its tarball (fetched once into the cache).
    pub fn vehicles(&self, release: &Release) -> Result<Vec<crate::vehicles::Vehicle>> {
        crate::vehicles::of_tarball(&self.fetch(release)?)
    }

    /// The local path of `map` in `format` in `release`, unpacked in the cache: the
    /// format's file or folder, or with `file` one of a folder's files by role.
    pub fn map_data(&self, release: &Release, map: &str, format: &str, file: Option<&str>) -> Result<PathBuf> {
        let dir = self.unpack(release)?;
        let formats = crate::formats::of_dir(&dir)?;
        crate::formats::resolve(&dir, &formats, map, format, file)
    }

    /// Fetches, verifies and installs `release` as `<packs_dir>/<name>`. An identical pack
    /// already installed is left alone without downloading anything.
    pub fn install(&self, release: &Release, packs_dir: &Path, opts: &InstallOptions) -> Result<InstalledPack> {
        if let Some(found) = pack::installed(packs_dir, &release.expected()) {
            if opts.base_release.as_deref().is_none_or(|b| b == release.pack.base_release) {
                return Ok(InstalledPack { bytes: release.pack.size, ..found });
            }
        }
        let tarball = self.fetch(release)?;
        pack::install(&tarball, packs_dir, &release.expected(), opts)
    }
}

/// Where a download comes from: a (signed) S3 bucket, a public Hugging Face repository,
/// or a Google Drive read through rclone.
enum Source<'a> {
    S3(Bucket<'a>),
    HuggingFace(&'a HfStorage),
    Rclone(&'a RcloneStorage, &'a Rclone),
}

type Body = Box<dyn Read + Send>;

impl<'a> Source<'a> {
    fn new(storage: &'a Storage, credentials: Option<&'a Credentials>, rclone: &'a Rclone) -> Self {
        match storage {
            Storage::S3(config) => Self::S3(Bucket { config, credentials }),
            Storage::HuggingFace(hf) => Self::HuggingFace(hf),
            Storage::Rclone(config) => Self::Rclone(config, rclone),
        }
    }

    fn get(&self, http: &Http, path: &str) -> Result<Body> {
        Ok(match self {
            Self::S3(b) => Box::new(b.get(http, path)?),
            Self::HuggingFace(hf) => Box::new(crate::hf::get(http, hf, path)?),
            Self::Rclone(storage, rclone) => Box::new(rclone.open(storage, path, 0)?),
        })
    }

    fn get_from(&self, http: &Http, path: &str, offset: u64) -> Result<Option<Body>> {
        Ok(match self {
            Self::S3(b) => b.get_from(http, path, offset)?.map(|r| Box::new(r) as Body),
            Self::HuggingFace(hf) => crate::hf::get_from(http, hf, path, offset)?.map(|r| Box::new(r) as Body),
            Self::Rclone(storage, rclone) => Some(Box::new(rclone.open(storage, path, offset)?)),
        })
    }
}

/// What `publish` uploads and appends to the manifest.
#[derive(Debug, Clone, Default)]
pub struct PublishOptions {
    /// Object key relative to `storage.prefix`; default: the tarball's file name.
    pub key: Option<String>,
    /// Upload the tarball (false: only add the manifest entry; it was uploaded otherwise).
    pub upload: bool,
    /// Replace an object already in the bucket under that key.
    pub overwrite: bool,
    pub description: Option<String>,
    /// Multipart part size in bytes (default 64 MiB); files up to one part go up in one PUT.
    pub part_size: Option<u64>,
    /// How rclone storage is written ([`Rclone::from_env`] by default).
    pub rclone: Option<Rclone>,
}

/// A checked publication: the manifest entry for a tarball, and where it goes.
#[derive(Debug, Clone, Serialize)]
pub struct PublishPlan {
    pub entry: PackEntry,
    pub storage: Storage,
    /// Path of the tarball in the bucket / repository (`storage.prefix` + key).
    pub object_key: String,
}

/// Reads the pack `tarball` (manifest, SHA-256, size) and checks that it can be added to
/// the manifest at `manifest_path`: a valid entry, and no published release with the same
/// name, version, base release and platform. Nothing is changed.
pub fn plan_publish(manifest_path: &Path, tarball: &Path, opts: &PublishOptions) -> Result<PublishPlan> {
    let manifest = read_manifest_file(manifest_path)?.1;
    // The manifest and the indexes come from one pass over the tarball, however large it is.
    let members = pack::read_members(
        tarball,
        &[pack::MANIFEST_NAME, crate::formats::ASSET_FILE, crate::vehicles::VEHICLES_FILE],
    )?;
    let data = |rel: &str| members.get(rel).map(|m| m.data.as_slice());
    let pm = pack::built_manifest(tarball, members.get(pack::MANIFEST_NAME))?;
    let formats =
        crate::formats::from_parts(data(pack::MANIFEST_NAME).unwrap_or_default(), data(crate::formats::ASSET_FILE))?;
    let vehicles = crate::vehicles::from_optional(data(crate::vehicles::VEHICLES_FILE))?;
    let key = match &opts.key {
        Some(k) => k.clone(),
        None => tarball
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::Usage("the tarball has no usable file name; pass a key".into()))?
            .to_string(),
    };
    let entry = PackEntry {
        maps: pm.map_names(),
        vehicles: crate::vehicles::index(&vehicles),
        name: pm.name,
        version: pm.version,
        base_release: pm.base_release,
        platform: pm.platform,
        key,
        sha256: pack::sha256_file(tarball)?,
        size: fs::metadata(tarball)?.len(),
        description: opts.description.clone(),
        yanked: false,
        formats: crate::formats::index(&formats),
    };
    debug_assert!(is_sha256(&entry.sha256));
    check_new_entry(&manifest, &entry)?;
    Ok(PublishPlan { object_key: manifest.storage.object_key(&entry.key), storage: manifest.storage, entry })
}

fn read_manifest_file(path: &Path) -> Result<(String, Manifest)> {
    let text = fs::read_to_string(path).map_err(|e| Error::Usage(format!("cannot read {}: {e}", path.display())))?;
    let manifest = Manifest::parse(&text, &path.display().to_string())?;
    Ok((text, manifest))
}

fn check_new_entry(manifest: &Manifest, entry: &PackEntry) -> Result<()> {
    if let Some(p) = manifest.packs.iter().find(|p| {
        p.name == entry.name
            && p.version == entry.version
            && p.base_release == entry.base_release
            && p.platform.eq_ignore_ascii_case(&entry.platform)
    }) {
        return Err(Error::Usage(format!(
            "{} {} ({}, {}) is already published (sha256 {}); published releases never change, bump the version",
            p.name, p.version, p.base_release, p.platform, p.sha256
        )));
    }
    // Validate the new entry with the same rules as the rest of the file.
    let mut check = manifest.clone();
    check.packs.push(entry.clone());
    Manifest::parse(&toml::to_string(&check).map_err(|e| Error::Usage(e.to_string()))?, "the new entry")?;
    Ok(())
}

/// Appends `entry` (from [`plan_publish`], once its file is uploaded) to the manifest at
/// `manifest_path`, checking again that it is new. Existing text and comments are kept.
pub fn append_entry(manifest_path: &Path, entry: &PackEntry) -> Result<()> {
    let (mut text, manifest) = read_manifest_file(manifest_path)?;
    check_new_entry(&manifest, entry)?;
    #[derive(Serialize)]
    struct Append<'a> {
        pack: [&'a PackEntry; 1],
    }
    let block = toml::to_string(&Append { pack: [entry] }).map_err(|e| Error::Usage(e.to_string()))?;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push('\n');
    text.push_str(&block);
    let tmp = manifest_path.with_extension("toml.tmp");
    fs::write(&tmp, &text)?;
    fs::rename(&tmp, manifest_path)?;
    Ok(())
}

/// Uploads `tarball` to the S3 bucket with write credentials (multipart above one part).
fn upload_to_bucket(
    storage: &StorageConfig,
    plan: &PublishPlan,
    tarball: &Path,
    opts: &PublishOptions,
    upload_credentials: Option<&Credentials>,
) -> Result<()> {
    let creds = upload_credentials.ok_or_else(|| {
        Error::Usage(
            "uploading needs write credentials for the bucket: set CARLA_PACK_UPLOAD_ACCESS_KEY_ID and \
             CARLA_PACK_UPLOAD_SECRET_ACCESS_KEY (or AWS_*), or upload yourself and pass --no-upload"
                .into(),
        )
    })?;
    let http = http_client()?;
    let bucket = Bucket { config: storage, credentials: Some(creds) };
    if !opts.overwrite && bucket.head(&http, &plan.object_key)?.is_some() {
        return Err(Error::Usage(format!(
            "{} already exists in bucket {}; pass overwrite to replace it",
            plan.object_key, storage.bucket
        )));
    }
    bucket.put_file(&http, &plan.object_key, tarball, opts.part_size.unwrap_or(crate::s3::DEFAULT_PART_SIZE))
}

/// Adds the pack `tarball` to the manifest file at `manifest_path` (a checkout of the pack
/// repository) and, with `opts.upload`, uploads it to the S3 bucket with `upload_credentials`
/// (write access, from the environment). The manifest entry is appended, so comments survive;
/// commit and push it to publish. Uploads to Hugging Face are done by the Python package
/// (`carla_pack_registry.publish`, through huggingface_hub) between [`plan_publish`] and
/// [`append_entry`].
pub fn publish(
    manifest_path: &Path,
    tarball: &Path,
    opts: &PublishOptions,
    upload_credentials: Option<&Credentials>,
) -> Result<PackEntry> {
    let plan = plan_publish(manifest_path, tarball, opts)?;
    if opts.upload {
        match &plan.storage {
            Storage::S3(storage) => upload_to_bucket(storage, &plan, tarball, opts, upload_credentials)?,
            Storage::Rclone(storage) => match &opts.rclone {
                Some(rclone) => rclone.upload(storage, tarball, &plan.object_key, opts.overwrite)?,
                None => Rclone::from_env().upload(storage, tarball, &plan.object_key, opts.overwrite)?,
            },
            Storage::HuggingFace(hf) => {
                return Err(Error::Usage(format!(
                    "uploading to Hugging Face goes through the Python package (`carla-pack publish`, or \
                     carla_pack_registry.publish with huggingface_hub installed); or upload with \
                     `hf upload {} {} {} --repo-type {}` and publish with --no-upload",
                    hf.repo,
                    tarball.display(),
                    plan.object_key,
                    hf.repo_type.as_str()
                )));
            }
        }
    }
    append_entry(manifest_path, &plan.entry)?;
    Ok(plan.entry)
}
