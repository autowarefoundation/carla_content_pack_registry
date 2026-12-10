//! `carla-packs.toml`: the file at the root of a pack repository. It says where the packs
//! are stored and lists every published pack with its SHA-256. Reading it through the
//! GitHub API is the access check: GitHub answers 404 to anyone without read access.
//!
//! ```toml
//! schema = 1
//!
//! [storage]                         # type = "s3" (the default): any S3-compatible bucket
//! endpoint = "https://<account>.r2.cloudflarestorage.com"
//! region = "auto"
//! bucket = "carla-packs"
//! prefix = "packs/"                 # optional
//! credentials = "github-release"    # or "anonymous" for a public bucket
//!
//! # or, for public packs on the Hugging Face Hub:
//! # [storage]
//! # type = "huggingface"
//! # repo = "AutowareFoundation/carla-packs"
//! # repo_type = "dataset"           # default; or "model"
//! # revision = "main"               # default; a branch, tag or commit
//! # prefix = "packs/"
//!
//! # or, for packs on a Google Drive shared drive, read through rclone with each user's
//! # own Google account (who may read them is the drive's sharing):
//! # [storage]
//! # type = "rclone"
//! # backend = "drive"
//! # team_drive = "0ABcdEfGhIjKlUk9PVA"  # the shared drive's ID
//! # root_folder_id = "1a2b3c…"        # optional: a folder in it (or a shared folder)
//! # prefix = "packs/"
//!
//! [[pack]]
//! name = "Town01Pack"
//! version = "1.0.0"
//! base_release = "carla-0.10.0-Linux"
//! platform = "Linux"
//! key = "Town01Pack-1.0.0-carla-0.10.0-Linux.tar.gz"
//! sha256 = "…"
//! size = 123456
//! maps = ["Town01_Opt"]
//! vehicles = ["vehicle.acme.rover"]  # written by publish, from Content/Config/Vehicles.json
//! ```
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::pack::{is_clean_relpath, is_pack_name};

pub const MANIFEST_FILE: &str = "carla-packs.toml";
pub const SCHEMA: u32 = 1;
/// Release tag and asset name the credential workflow publishes to.
pub const DEFAULT_CREDENTIALS_TAG: &str = "carla-pack-credentials";
pub const CREDENTIALS_ASSET: &str = "credentials.json";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub storage: Storage,
    #[serde(default, rename = "pack")]
    pub packs: Vec<PackEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialMode {
    /// Read-only credentials published as a release asset of the (private) pack repository.
    GithubRelease,
    /// A public bucket: unsigned requests.
    Anonymous,
}

/// How a storage's downloads are authorised, whatever its type (what `carla-pack
/// credentials` reports).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccessMode {
    /// Read-only credentials vended through the pack repository's release.
    GithubRelease,
    /// No credentials: a public bucket or Hugging Face repository.
    Anonymous,
    /// Each user's own rclone remote (their Google account): the storage's sharing decides.
    Rclone,
}

impl From<CredentialMode> for AccessMode {
    fn from(mode: CredentialMode) -> Self {
        match mode {
            CredentialMode::GithubRelease => Self::GithubRelease,
            CredentialMode::Anonymous => Self::Anonymous,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Addressing {
    /// `https://endpoint/bucket/key` (R2, MinIO, SeaweedFS, S3).
    #[default]
    Path,
    /// `https://bucket.endpoint/key`.
    Virtual,
}

/// Where the packs of a repository are stored.
#[derive(Debug, Clone)]
pub enum Storage {
    /// An S3-compatible bucket (AWS S3, Cloudflare R2, MinIO, SeaweedFS).
    S3(StorageConfig),
    /// A public repository on the Hugging Face Hub (read anonymously).
    HuggingFace(HfStorage),
    /// A Google Drive shared drive (or folder), read through rclone as the user.
    Rclone(RcloneStorage),
}

/// `[storage]` with its `type` tag; a table without one is `s3`.
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum TaggedStorage {
    S3(StorageConfig),
    Huggingface(HfStorage),
    Rclone(RcloneStorage),
}

impl<'de> Deserialize<'de> for Storage {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let mut table = toml::Table::deserialize(d)?;
        table.entry("type").or_insert_with(|| "s3".into());
        let tagged = TaggedStorage::deserialize(toml::Value::Table(table)).map_err(serde::de::Error::custom)?;
        Ok(match tagged {
            TaggedStorage::S3(c) => Self::S3(c),
            TaggedStorage::Huggingface(c) => Self::HuggingFace(c),
            TaggedStorage::Rclone(c) => Self::Rclone(c),
        })
    }
}

impl Serialize for Storage {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::S3(c) => TaggedStorage::S3(c.clone()).serialize(s),
            Self::HuggingFace(c) => TaggedStorage::Huggingface(c.clone()).serialize(s),
            Self::Rclone(c) => TaggedStorage::Rclone(c.clone()).serialize(s),
        }
    }
}

impl Storage {
    fn validate(&self) -> std::result::Result<(), String> {
        match self {
            Self::S3(c) => c.validate(),
            Self::HuggingFace(c) => c.validate(),
            Self::Rclone(c) => c.validate(),
        }
    }

    pub fn prefix(&self) -> &str {
        match self {
            Self::S3(c) => &c.prefix,
            Self::HuggingFace(c) => &c.prefix,
            Self::Rclone(c) => &c.prefix,
        }
    }

    /// Path of a pack's key in the bucket / repository.
    pub fn object_key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix())
    }

    /// How downloads are authorised: vended credentials, or none.
    pub fn credential_mode(&self) -> AccessMode {
        match self {
            Self::S3(c) => c.credentials.into(),
            Self::HuggingFace(_) => AccessMode::Anonymous,
            Self::Rclone(_) => AccessMode::Rclone,
        }
    }

    /// "bucket carla-packs" / "Hugging Face dataset org/name", for messages.
    pub fn describe(&self) -> String {
        match self {
            Self::S3(c) => format!("bucket {}", c.bucket),
            Self::HuggingFace(c) => format!("Hugging Face {} {}", c.repo_type.as_str(), c.repo),
            Self::Rclone(c) => c.describe(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum HfRepoType {
    #[default]
    Dataset,
    Model,
}

impl HfRepoType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dataset => "dataset",
            Self::Model => "model",
        }
    }
}

/// A public Hugging Face repository holding the packs. Downloads are anonymous
/// `resolve` URLs; the SHA-256 in the manifest pins the bytes whatever the revision.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HfStorage {
    /// `OWNER/NAME`.
    pub repo: String,
    #[serde(default)]
    pub repo_type: HfRepoType,
    /// Branch, tag or commit; default `main`.
    #[serde(default = "default_revision")]
    pub revision: String,
    #[serde(default)]
    pub prefix: String,
    /// The Hub; default https://huggingface.co (a mirror, or tests).
    #[serde(default = "default_hf_endpoint")]
    pub endpoint: String,
}

fn default_revision() -> String {
    "main".into()
}

fn default_hf_endpoint() -> String {
    "https://huggingface.co".into()
}

impl HfStorage {
    fn validate(&self) -> std::result::Result<(), String> {
        validate_endpoint(&self.endpoint)?;
        if !matches!(RepoSource::parse(&self.repo), Ok(RepoSource::GitHub(_))) {
            return Err(format!("storage.repo {:?} must be OWNER/NAME", self.repo));
        }
        if self.revision.is_empty()
            || self.revision.contains(['?', '#', ' ', '\\'])
            || !is_clean_relpath(&self.revision)
        {
            return Err(format!("storage.revision {:?} is not a valid revision", self.revision));
        }
        validate_prefix(&self.prefix)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RcloneBackend {
    /// Google Drive (rclone's `drive` backend).
    Drive,
}

impl RcloneBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drive => "drive",
        }
    }
}

/// Packs on a Google Drive shared drive (or in a shared folder), read and written through
/// rclone with each user's own Google account: whoever the drive is shared with may fetch
/// them. Which drive and folder is fixed here, so every user's remote reads the same files
/// whatever its own configuration says; the SHA-256 in the manifest pins the bytes.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RcloneStorage {
    pub backend: RcloneBackend,
    /// ID of the shared drive (the last part of its `drive.google.com/drive/folders/` URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_drive: Option<String>,
    /// ID of a folder (in the shared drive, or a folder shared with the users).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_folder_id: Option<String>,
    #[serde(default)]
    pub prefix: String,
}

/// Google Drive file and drive IDs: URL-safe base64-ish, no separators.
fn is_drive_id(id: &str) -> bool {
    (10..=128).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

impl RcloneStorage {
    fn validate(&self) -> std::result::Result<(), String> {
        for (field, value) in [("team_drive", &self.team_drive), ("root_folder_id", &self.root_folder_id)] {
            if let Some(id) = value {
                if !is_drive_id(id) {
                    return Err(format!("storage.{field} {id:?} is not a Google Drive ID"));
                }
            }
        }
        if self.team_drive.is_none() && self.root_folder_id.is_none() {
            // Without either, every user's remote would start at their own "My Drive".
            return Err(
                "storage needs team_drive (a shared drive's ID) or root_folder_id (a shared folder's ID)".into()
            );
        }
        validate_prefix(&self.prefix)
    }

    /// "Google Drive shared drive 0AB…" / "Google Drive folder 1a2…", for messages.
    pub fn describe(&self) -> String {
        match (&self.team_drive, &self.root_folder_id) {
            (Some(d), Some(f)) => format!("Google Drive folder {f} in shared drive {d}"),
            (Some(d), None) => format!("Google Drive shared drive {d}"),
            (None, Some(f)) => format!("Google Drive folder {f}"),
            (None, None) => "Google Drive".into(),
        }
    }
}

fn validate_endpoint(endpoint: &str) -> std::result::Result<(), String> {
    let url = Url::parse(endpoint).map_err(|e| format!("storage.endpoint: {e}"))?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err("storage.endpoint must be https:// (http:// only for localhost)".into());
    }
    if url.path() != "/" || url.query().is_some() || !url.username().is_empty() || url.password().is_some() {
        return Err("storage.endpoint must be a bare origin such as https://<account>.r2.cloudflarestorage.com".into());
    }
    Ok(())
}

fn validate_prefix(prefix: &str) -> std::result::Result<(), String> {
    if !(prefix.is_empty() || prefix.ends_with('/') && is_clean_relpath(&prefix[..prefix.len() - 1])) {
        return Err(format!("storage.prefix {prefix:?} must be a relative path ending in /"));
    }
    Ok(())
}

/// `[storage]` of an S3-compatible bucket.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    pub endpoint: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub bucket: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub addressing: Addressing,
    pub credentials: CredentialMode,
    #[serde(default = "default_tag")]
    pub credentials_tag: String,
}

fn default_region() -> String {
    "auto".into()
}

fn default_tag() -> String {
    DEFAULT_CREDENTIALS_TAG.into()
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackEntry {
    pub name: String,
    pub version: String,
    pub base_release: String,
    pub platform: String,
    /// Object key, relative to `storage.prefix`.
    pub key: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub maps: Vec<String>,
    /// The vehicle blueprint ids (`vehicle.<make>.<model>`) the pack adds, from its
    /// `Content/Config/Vehicles.json`; what a vehicle search looks at. Written by
    /// `publish`; a release published before has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vehicles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Withdrawn: never selected unless pinned by SHA-256.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub yanked: bool,
    /// Each map's data formats (`opendrive`, `lanelet2`, …), as the pack's
    /// `carla-pack.json` and optional asset file name them; what `--format` searches.
    /// Written by `publish`; a release published before has none, and is found by map
    /// name only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub formats: BTreeMap<String, Vec<String>>,
}

impl Manifest {
    pub fn parse(text: &str, origin: &str) -> Result<Self> {
        let m: Self = toml::from_str(text).map_err(|e| Error::Manifest(format!("{origin}: {e}")))?;
        m.validate().map_err(|e| Error::Manifest(format!("{origin}: {e}")))?;
        Ok(m)
    }

    fn validate(&self) -> std::result::Result<(), String> {
        if self.schema != SCHEMA {
            return Err(format!("unsupported schema {} (this client reads schema {SCHEMA})", self.schema));
        }
        self.storage.validate()?;
        let mut seen = HashSet::new();
        for p in &self.packs {
            p.validate()?;
            if !seen.insert((&p.name, &p.version, &p.base_release, &p.platform)) {
                return Err(format!("{} {} ({}, {}) is listed twice", p.name, p.version, p.base_release, p.platform));
            }
        }
        Ok(())
    }
}

impl StorageConfig {
    fn validate(&self) -> std::result::Result<(), String> {
        validate_endpoint(&self.endpoint)?;
        let b = &self.bucket;
        if b.len() < 3
            || b.len() > 63
            || !b.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'.')
        {
            return Err(format!("storage.bucket {b:?} is not a valid bucket name"));
        }
        if !self.region.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') || self.region.is_empty() {
            return Err(format!("storage.region {:?} is not a valid region", self.region));
        }
        validate_prefix(&self.prefix)?;
        if self.credentials_tag.is_empty() || self.credentials_tag.contains(['/', ' ']) {
            return Err(format!("storage.credentials_tag {:?} is not a valid tag", self.credentials_tag));
        }
        Ok(())
    }
}

impl PackEntry {
    fn validate(&self) -> std::result::Result<(), String> {
        if !is_pack_name(&self.name) {
            return Err(format!("invalid pack name {:?}", self.name));
        }
        for (field, value) in
            [("version", &self.version), ("base_release", &self.base_release), ("platform", &self.platform)]
        {
            if value.is_empty() || value.contains(['/', '@', ' ']) {
                return Err(format!("{}: invalid {field} {value:?}", self.name));
            }
        }
        if !is_clean_relpath(&self.key) {
            return Err(format!("{} {}: invalid key {:?}", self.name, self.version, self.key));
        }
        if !is_sha256(&self.sha256) {
            return Err(format!("{} {}: sha256 must be 64 lower-case hex digits", self.name, self.version));
        }
        if let Some(v) = self.vehicles.iter().find(|v| !crate::vehicles::is_vehicle_id(v)) {
            return Err(format!(
                "{} {}: {v:?} is not a vehicle blueprint id (vehicle.<make>.<model>, lower case)",
                self.name, self.version
            ));
        }
        Ok(())
    }
}

pub fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// How a pack repository on the Hugging Face Hub is named: `hf:OWNER/NAME`, a public
/// dataset with `carla-packs.toml` at its root.
pub const HF_REPO_PREFIX: &str = "hf:";

/// Pack repositories every client searches unless told otherwise: the Autoware
/// Foundation's public packs on the Hugging Face Hub.
pub const DEFAULT_REPOS: &[&str] = &["hf:AutowareFoundation/carla-packs"];

/// Where a pack repository's `carla-packs.toml` is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoSource<'a> {
    /// `OWNER/REPO` on GitHub, read with the user's token: the access check.
    GitHub(&'a str),
    /// `hf:OWNER/NAME`, a public Hugging Face dataset read anonymously.
    HuggingFace(&'a str),
}

impl<'a> RepoSource<'a> {
    pub fn parse(repo: &'a str) -> Result<Self> {
        let ok =
            |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'));
        let (path, source): (&str, fn(&'a str) -> Self) = match repo.strip_prefix(HF_REPO_PREFIX) {
            Some(path) => (path, Self::HuggingFace),
            None => (repo, Self::GitHub),
        };
        match path.split_once('/') {
            Some((owner, name)) if ok(owner) && ok(name) && name != "." && name != ".." => Ok(source(path)),
            _ => Err(Error::Usage(format!(
                "{repo:?} is not a pack repository (expected OWNER/REPO on GitHub, or hf:OWNER/NAME on Hugging Face)"
            ))),
        }
    }
}

/// `OWNER/REPO` (GitHub) or `hf:OWNER/NAME` (Hugging Face): a pack repository name.
pub fn validate_repo(repo: &str) -> Result<()> {
    RepoSource::parse(repo).map(|_| ())
}

/// `OWNER/REPO/PACK[@VERSION]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRef {
    pub repo: String,
    pub name: String,
    pub version: Option<String>,
}

impl PackRef {
    pub fn parse(text: &str) -> Result<Self> {
        let bad = || {
            Error::Usage(format!(
                "{text:?} is not a pack reference (expected OWNER/REPO/PACK[@VERSION], or hf:OWNER/NAME/PACK[@VERSION])"
            ))
        };
        let (path, version) = match text.trim().split_once('@') {
            Some((p, v)) if !v.is_empty() => (p, Some(v.to_string())),
            Some(_) => return Err(bad()),
            None => (text.trim(), None),
        };
        let (hf, path) = match path.strip_prefix(HF_REPO_PREFIX) {
            Some(rest) => (HF_REPO_PREFIX, rest),
            None => ("", path),
        };
        let mut parts = path.split('/');
        let (Some(owner), Some(repo), Some(name), None) = (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        let repo = format!("{hf}{owner}/{repo}");
        validate_repo(&repo).map_err(|_| bad())?;
        if !is_pack_name(name) {
            return Err(bad());
        }
        Ok(Self { repo, name: name.to_string(), version })
    }
}

impl std::fmt::Display for PackRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.repo, self.name)?;
        if let Some(v) = &self.version {
            write!(f, "@{v}")?;
        }
        Ok(())
    }
}

/// Narrows the releases a reference or map name can select.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub base_release: Option<String>,
    pub platform: Option<String>,
    /// Pins one exact artifact (a lock file); also selects yanked releases.
    pub sha256: Option<String>,
    /// Only releases indexed as carrying this data format for some map (for the map
    /// searched, in a map search).
    pub format: Option<String>,
    /// In a map search, also take the maps a release's format index names, which
    /// includes maps a pack carries data for in its asset file and not as a CARLA level.
    pub assets: bool,
}

impl Filter {
    pub fn matches(&self, p: &PackEntry) -> bool {
        self.base_release.as_ref().is_none_or(|b| *b == p.base_release)
            && self.platform.as_ref().is_none_or(|x| x.eq_ignore_ascii_case(&p.platform))
            && match &self.sha256 {
                Some(s) => s.eq_ignore_ascii_case(&p.sha256),
                None => !p.yanked,
            }
            && self.format.as_ref().is_none_or(|f| p.formats.values().any(|fs| fs.contains(f)))
    }

    /// [`Filter::matches`], with the format, if any, carried for `map` in particular.
    pub fn matches_map(&self, p: &PackEntry, map: &str) -> bool {
        self.matches(p) && self.format.as_ref().is_none_or(|f| p.formats.get(map).is_some_and(|fs| fs.contains(f)))
    }
}

/// Picks the newest of `candidates`; an error when the newest version exists for several
/// base releases or platforms and the filter does not say which.
pub fn select<T>(candidates: Vec<T>, entry: impl Fn(&T) -> &PackEntry, what: &str) -> Result<T> {
    let mut candidates = candidates;
    candidates.sort_by(|a, b| compare_versions(&entry(b).version, &entry(a).version));
    let Some(first) = candidates.first() else {
        return Err(Error::NotFound(format!("no release of {what} matches")));
    };
    let newest = entry(first).version.clone();
    let tied: Vec<String> = candidates
        .iter()
        .filter(|c| compare_versions(&entry(c).version, &newest) == Ordering::Equal)
        .map(|c| format!("{} {} ({}, {})", entry(c).name, entry(c).version, entry(c).base_release, entry(c).platform))
        .collect();
    if tied.len() > 1 {
        return Err(Error::Usage(format!(
            "{what} is ambiguous: {}; choose with base_release / platform",
            tied.join(", ")
        )));
    }
    Ok(candidates.swap_remove(0))
}

/// Compares versions chunk by chunk (`1.10.0` > `1.9.2`); numeric chunks compare as numbers.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let split = |s: &str| s.split(['.', '-', '+', '_']).map(str::to_string).collect::<Vec<_>>();
    let (a, b) = (split(a), split(b));
    for (x, y) in a.iter().zip(&b) {
        let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            (Ok(_), Err(_)) => Ordering::Greater, // 1.0.0 > 1.0.0-rc1
            (Err(_), Ok(_)) => Ordering::Less,
            _ => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    // One is a prefix of the other: `1.0.1` > `1.0`, but `1.0.0` > `1.0.0-rc1`.
    let tail_is_number = |v: &[String]| v.get(a.len().min(b.len())).is_some_and(|c| c.parse::<u64>().is_ok());
    match a.len().cmp(&b.len()) {
        Ordering::Greater if !tail_is_number(&a) => Ordering::Less,
        Ordering::Less if !tail_is_number(&b) => Ordering::Greater,
        ord => ord,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn manifest(extra: &str) -> String {
        format!(
            "schema = 1\n[storage]\nendpoint = \"https://acc.r2.cloudflarestorage.com\"\nbucket = \"packs\"\n\
             credentials = \"github-release\"\n{extra}"
        )
    }

    fn pack(version: &str, base: &str) -> String {
        format!(
            "[[pack]]\nname = \"Town01Pack\"\nversion = \"{version}\"\nbase_release = \"{base}\"\nplatform = \"Linux\"\n\
             key = \"Town01Pack-{version}.tar.gz\"\nsha256 = \"{SHA}\"\nsize = 1\nmaps = [\"Town01\"]\n"
        )
    }

    #[test]
    fn parses_and_validates() {
        let m = Manifest::parse(&manifest(&pack("1.0.0", "carla-0.10.0-Linux")), "t").unwrap();
        let Storage::S3(storage) = &m.storage else { panic!("a table without type is s3") };
        assert_eq!(storage.region, "auto");
        assert_eq!(storage.credentials_tag, DEFAULT_CREDENTIALS_TAG);
        assert_eq!(m.packs[0].maps, ["Town01"]);

        let dup = manifest(&format!("{}{}", pack("1.0.0", "r"), pack("1.0.0", "r")));
        assert!(Manifest::parse(&dup, "t").unwrap_err().to_string().contains("twice"));
        for bad in [
            manifest("").replace("https://acc.r2.cloudflarestorage.com", "http://example.com"),
            manifest("").replace("https://acc.r2.cloudflarestorage.com", "https://x.com/path"),
            manifest("").replace("packs", "Bad_Bucket"),
            manifest("unknown = 1\n"),
            manifest(&pack("1.0.0", "r").replace(SHA, "abc")),
            manifest(&pack("1.0.0", "r").replace("Town01Pack-1.0.0.tar.gz", "../x")),
            manifest("").replace("schema = 1", "schema = 2"),
        ] {
            assert!(Manifest::parse(&bad, "t").is_err(), "{bad}");
        }
        assert!(
            Manifest::parse(
                &manifest("").replace("https://acc.r2.cloudflarestorage.com", "http://127.0.0.1:8333"),
                "t"
            )
            .is_ok()
        );
    }

    #[test]
    fn hugging_face_storage() {
        let hf = |extra: &str| {
            format!("schema = 1\n[storage]\ntype = \"huggingface\"\nrepo = \"AutowareFoundation/carla-packs\"\n{extra}")
        };
        let m = Manifest::parse(&format!("{}{}", hf(""), pack("1.0.0", "r")), "t").unwrap();
        let Storage::HuggingFace(s) = &m.storage else { panic!("{:?}", m.storage) };
        assert_eq!(
            (s.repo_type, s.revision.as_str(), s.endpoint.as_str()),
            (HfRepoType::Dataset, "main", "https://huggingface.co")
        );
        assert_eq!(m.storage.credential_mode(), AccessMode::Anonymous);
        assert_eq!(m.storage.describe(), "Hugging Face dataset AutowareFoundation/carla-packs");

        // The manifest survives a round trip (publish re-serialises it to validate a new entry).
        let again = Manifest::parse(&toml::to_string(&m).unwrap(), "t").unwrap();
        assert!(matches!(again.storage, Storage::HuggingFace(_)));
        let s3 = Manifest::parse(&manifest(""), "t").unwrap();
        assert!(matches!(Manifest::parse(&toml::to_string(&s3).unwrap(), "t").unwrap().storage, Storage::S3(_)));

        for bad in [
            hf("bucket = \"packs\"\n"), // an S3 key on a Hugging Face storage
            hf("revision = \"../x\"\n"),
            hf("repo_type = \"space\"\n"),
            hf("").replace("AutowareFoundation/carla-packs", "no-owner"),
            hf("").replace("AutowareFoundation/carla-packs", "hf:AutowareFoundation/carla-packs"),
            hf("").replace("huggingface", "gcs"),
            manifest("").replace("[storage]", "[storage]\ntype = \"huggingface\""), // S3 keys on it
        ] {
            assert!(Manifest::parse(&bad, "t").is_err(), "{bad}");
        }
        assert!(Manifest::parse(&manifest("").replace("[storage]", "[storage]\ntype = \"s3\""), "t").is_ok());
    }

    #[test]
    fn rclone_storage() {
        let drive = |extra: &str| format!("schema = 1\n[storage]\ntype = \"rclone\"\nbackend = \"drive\"\n{extra}");
        let shared = drive("team_drive = \"0ABcdEfGhIjKlUk9PVA\"\nprefix = \"packs/\"\n");
        let m = Manifest::parse(&format!("{shared}{}", pack("1.0.0", "r")), "t").unwrap();
        let Storage::Rclone(s) = &m.storage else { panic!("{:?}", m.storage) };
        assert_eq!(
            (s.backend, s.team_drive.as_deref(), s.root_folder_id.as_deref()),
            (RcloneBackend::Drive, Some("0ABcdEfGhIjKlUk9PVA"), None)
        );
        assert_eq!(m.storage.credential_mode(), AccessMode::Rclone);
        assert_eq!(m.storage.describe(), "Google Drive shared drive 0ABcdEfGhIjKlUk9PVA");
        assert_eq!(m.storage.object_key("a.tar.gz"), "packs/a.tar.gz");
        let again = Manifest::parse(&toml::to_string(&m).unwrap(), "t").unwrap();
        assert!(matches!(again.storage, Storage::Rclone(_)));
        assert!(Manifest::parse(&drive("root_folder_id = \"1a2b3c4d5e6f7g8h9i0j\"\n"), "t").is_ok());

        for bad in [
            drive(""), // neither a shared drive nor a folder: each user's own My Drive
            drive("team_drive = \"0AB,root_folder_id=x\"\n"), // no smuggled rclone options
            drive("team_drive = \"0AB'cd:efghij\"\n"),
            drive("root_folder_id = \"short\"\n"),
            drive("team_drive = \"0ABcdEfGhIjKlUk9PVA\"\nprefix = \"../\"\n"),
            drive("team_drive = \"0ABcdEfGhIjKlUk9PVA\"\nbucket = \"x\"\n"),
            drive("team_drive = \"0ABcdEfGhIjKlUk9PVA\"\n").replace("\"drive\"", "\"onedrive\""),
            manifest("").replace("github-release", "rclone"),
        ] {
            assert!(Manifest::parse(&bad, "t").is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_references() {
        let r = PackRef::parse("tier4/carla-packs/Town01Pack@1.2.0").unwrap();
        assert_eq!(
            (r.repo.as_str(), r.name.as_str(), r.version.as_deref()),
            ("tier4/carla-packs", "Town01Pack", Some("1.2.0"))
        );
        assert_eq!(r.to_string(), "tier4/carla-packs/Town01Pack@1.2.0");
        assert_eq!(PackRef::parse("o/r/P").unwrap().version, None);
        let hf = PackRef::parse("hf:AutowareFoundation/carla-packs/Town01Pack").unwrap();
        assert_eq!(hf.repo, "hf:AutowareFoundation/carla-packs");
        assert_eq!(hf.to_string(), "hf:AutowareFoundation/carla-packs/Town01Pack");
        assert_eq!(RepoSource::parse(&hf.repo).unwrap(), RepoSource::HuggingFace("AutowareFoundation/carla-packs"));
        assert_eq!(RepoSource::parse("o/r").unwrap(), RepoSource::GitHub("o/r"));
        for bad in ["hf:o", "hf:/r", "gh:o/r", "HF:o/r/x"] {
            assert!(RepoSource::parse(bad).is_err(), "{bad}");
        }
        for bad in ["o/r", "o/r/P@", "o/r/P/x", "o/../P", "o/r/1P", "o r/x/P", "hf:o/P", "hf:o/r/P/x"] {
            assert!(PackRef::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn selects_the_newest_unambiguous_release() {
        let m = Manifest::parse(
            &manifest(&format!(
                "{}{}{}{}",
                pack("1.9.2", "a"),
                pack("1.10.0", "a"),
                pack("1.10.0", "b"),
                pack("2.0.0-rc1", "a")
            )),
            "t",
        )
        .unwrap();
        let pick = |f: Filter| select(m.packs.iter().filter(|p| f.matches(p)).collect(), |p| *p, "Town01Pack");
        assert_eq!(pick(Filter::default()).unwrap().version, "2.0.0-rc1");
        assert_eq!(compare_versions("2.0.0-rc1", "1.10.0"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0", "1.0.0-rc1"), Ordering::Greater);
        let b = pick(Filter { base_release: Some("b".into()), ..Default::default() }).unwrap();
        assert_eq!(b.version, "1.10.0");
        assert!(matches!(
            pick(Filter { base_release: Some("zzz".into()), ..Default::default() }),
            Err(Error::NotFound(_))
        ));

        let tied = Manifest::parse(&manifest(&format!("{}{}", pack("1.0.0", "a"), pack("1.0.0", "b"))), "t").unwrap();
        let err = select(tied.packs.iter().collect(), |p| *p, "Town01Pack").unwrap_err().to_string();
        assert!(err.contains("ambiguous") && err.contains("(a, Linux)") && err.contains("(b, Linux)"), "{err}");
    }
}
