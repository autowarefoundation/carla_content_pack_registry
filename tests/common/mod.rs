//! Pack tarballs for tests: well-formed ones and hostile ones.
#![allow(dead_code)]
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy)]
pub enum Member<'a> {
    Dir,
    File(&'a [u8]),
    Symlink(&'a str),
}

/// A .tar.gz with members written verbatim (names are not sanitised, unlike tar::Builder's
/// path helpers, so hostile archives can be built too).
pub fn targz(members: &[(&str, Member)]) -> Vec<u8> {
    let mut b = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, m) in members {
        let mut h = tar::Header::new_gnu();
        h.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
        h.set_mode(0o644);
        match m {
            Member::Dir => {
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_cksum();
                b.append(&h, std::io::empty()).unwrap();
            }
            Member::File(data) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(data.len() as u64);
                h.set_cksum();
                b.append(&h, *data).unwrap();
            }
            Member::Symlink(target) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_link_name(target).unwrap();
                h.set_size(0);
                h.set_cksum();
                b.append(&h, std::io::empty()).unwrap();
            }
        }
    }
    b.into_inner().unwrap().finish().unwrap()
}

pub fn hex_sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

pub const PAK: &[u8] = b"pak-bytes";
pub const XODR: &[u8] = b"<OpenDRIVE/>";

pub fn manifest(name: &str, version: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let files: serde_json::Map<_, _> =
        files.iter().map(|(k, v)| (k.to_string(), json!(format!("sha256:{}", hex_sha256(v))))).collect();
    serde_json::to_vec(&json!({
        "name": name, "version": version, "carla_version": "0.10.0", "base_release": "carla-0.10.0-Linux",
        "engine": { "version": "5.8.0", "commit": "1f1548682db8" }, "platform": "Linux",
        "maps": [{ "name": "MiniTown", "package": "/MiniPack/Maps/MiniTown" }], "catalogs": [], "files": files,
    }))
    .unwrap()
}

/// A well-formed MiniPack providing the map MiniTown, holding (and listing) `files`;
/// `extra` members are appended as-is.
pub fn pack_with(version: &str, files: &[(&str, &[u8])], extra: &[(&str, Member)]) -> Vec<u8> {
    let m = manifest("MiniPack", version, files);
    let names: Vec<String> = files.iter().map(|(rel, _)| format!("MiniPack/{rel}")).collect();
    let mut members = vec![("MiniPack/", Member::Dir), ("MiniPack/carla-pack.json", Member::File(&m))];
    members.extend(names.iter().zip(files).map(|(name, (_, data))| (name.as_str(), Member::File(data))));
    members.extend(extra.iter().copied());
    targz(&members)
}

/// A well-formed MiniPack providing the map MiniTown; `extra` members are appended as-is.
pub fn mini_pack_version(version: &str, extra: &[(&str, Member)]) -> Vec<u8> {
    pack_with(
        version,
        &[("Content/Paks/Linux/MiniPack-Linux.pak", PAK), ("Content/Maps/OpenDrive/MiniTown.xodr", XODR)],
        extra,
    )
}

pub const VEHICLES: &[u8] =
    br#"{"Vehicles": [{"Make": "Acme", "Model": "Rover", "NumberOfWheels": 4, "BaseType": "car",
    "Class": "/MiniPack/Blueprints/Vehicles/Rover/BP_Rover.BP_Rover_C"}]}"#;

/// A well-formed MiniPack `version` providing the map MiniTown and the vehicle
/// `vehicle.acme.rover` (its `Content/Config/Vehicles.json`).
pub fn vehicle_pack(version: &str) -> Vec<u8> {
    pack_with(
        version,
        &[("Content/Paks/Linux/MiniPack-Linux.pak", PAK), ("Content/Config/Vehicles.json", VEHICLES)],
        &[],
    )
}

pub fn mini_pack(extra: &[(&str, Member)]) -> Vec<u8> {
    mini_pack_version("1.0.0", extra)
}

pub fn entries(dir: &std::path::Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    let mut v: Vec<_> = rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

/// `len` bytes that gzip cannot shrink (a fixed xorshift sequence).
pub fn incompressible(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A MiniPack whose tarball is larger than `min_len` bytes (an extra member pads it;
/// publishing only reads the manifest).
pub fn big_pack(min_len: usize) -> Vec<u8> {
    let pad = incompressible(min_len);
    mini_pack(&[("MiniPack/Content/padding.bin", Member::File(&pad))])
}
