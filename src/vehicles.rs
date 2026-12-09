//! The vehicles a pack adds to CARLA's blueprint library.
//!
//! A pack registers its vehicles in its catalog `Content/Config/Vehicles.json`, the
//! same shape as CARLA's own `VehicleParameters.json`; the server reads it by that name
//! when it mounts the pack, and each entry becomes the blueprint
//! `vehicle.<make>.<model>` (lower case):
//!
//! ```json
//! {"Vehicles": [{"Make": "Acme", "Model": "Rover",
//!                "Class": "/AcmePack/Blueprints/Vehicles/Rover/BP_Rover.BP_Rover_C",
//!                "NumberOfWheels": 4, "BaseType": "car"}]}
//! ```
//!
//! `publish` indexes a release by these blueprint ids (`vehicles` in
//! `carla-packs.toml`), which is what a vehicle search looks at.
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Where a pack carries its vehicle catalog, relative to the pack folder.
pub const VEHICLES_FILE: &str = "Content/Config/Vehicles.json";
/// Every vehicle blueprint id starts with this.
pub const PREFIX: &str = "vehicle.";

/// One vehicle of a pack's catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vehicle {
    /// The blueprint id, `vehicle.<make>.<model>` in lower case.
    pub id: String,
    pub make: String,
    pub model: String,
    /// The blueprint class (an Unreal object path).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub class: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_wheels: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Catalog {
    #[serde(default)]
    vehicles: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Entry {
    make: String,
    model: String,
    #[serde(default)]
    class: String,
    #[serde(default)]
    base_type: String,
    #[serde(default)]
    number_of_wheels: Option<u32>,
}

/// The blueprint id CARLA gives the vehicle `make` `model`.
pub fn blueprint_id(make: &str, model: &str) -> String {
    format!("{PREFIX}{make}.{model}").to_lowercase()
}

/// `wanted` as a blueprint id: lower case, with `vehicle.` added when it is missing
/// (`Acme.Rover` and `vehicle.acme.rover` name the same vehicle).
pub fn normalize(wanted: &str) -> String {
    let id = wanted.trim().to_lowercase();
    if id.starts_with(PREFIX) { id } else { format!("{PREFIX}{id}") }
}

/// Whether `id` can be a vehicle blueprint id: `vehicle.<make>.<model>`, lower case.
pub fn is_vehicle_id(id: &str) -> bool {
    id.strip_prefix(PREFIX).is_some_and(|rest| {
        rest.split_once('.').is_some_and(|(make, model)| !make.is_empty() && !model.is_empty())
            && !rest.chars().any(|c| c.is_control() || c.is_whitespace() || c.is_uppercase())
    })
}

/// The vehicles of a `Vehicles.json`, in file order (a later entry with the same id
/// replaces an earlier one, as on the server).
pub fn from_json(raw: &[u8]) -> Result<Vec<Vehicle>> {
    let catalog: Catalog =
        serde_json::from_slice(raw).map_err(|e| Error::Pack(format!("invalid {VEHICLES_FILE}: {e}")))?;
    let mut out: Vec<Vehicle> = Vec::new();
    for e in catalog.vehicles {
        let id = blueprint_id(&e.make, &e.model);
        if !is_vehicle_id(&id) {
            return Err(Error::Pack(format!(
                "{VEHICLES_FILE}: make {:?} and model {:?} do not make a blueprint id",
                e.make, e.model
            )));
        }
        let vehicle = Vehicle {
            id,
            make: e.make,
            model: e.model,
            class: e.class,
            base_type: e.base_type,
            number_of_wheels: e.number_of_wheels,
        };
        match out.iter_mut().find(|v| v.id == vehicle.id) {
            Some(v) => *v = vehicle,
            None => out.push(vehicle),
        }
    }
    Ok(out)
}

/// The vehicles of an optional catalog: none without one.
pub fn from_optional(raw: Option<&[u8]>) -> Result<Vec<Vehicle>> {
    raw.map_or_else(|| Ok(Vec::new()), from_json)
}

/// The vehicles of the pack folder `dir` (none when it has no catalog).
pub fn of_dir(dir: &Path) -> Result<Vec<Vehicle>> {
    from_optional(fs::read(dir.join(VEHICLES_FILE)).ok().as_deref())
}

/// The vehicles of the pack `tarball`, read out of it without unpacking the rest.
pub fn of_tarball(tarball: &Path) -> Result<Vec<Vehicle>> {
    let mut found = crate::pack::read_members(tarball, &[VEHICLES_FILE])?;
    from_optional(found.remove(VEHICLES_FILE).as_deref())
}

/// The blueprint ids of `vehicles`: what a repository manifest indexes a release by.
pub fn index(vehicles: &[Vehicle]) -> Vec<String> {
    let mut ids: Vec<String> = vehicles.iter().map(|v| v.id.clone()).collect();
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_entries_become_blueprint_ids() {
        let raw = br#"{"Vehicles": [
            {"Make": "Acme", "Model": "Rover", "Class": "/AcmePack/BP_Rover.BP_Rover_C", "NumberOfWheels": 4,
             "BaseType": "car", "HasLights": true, "RecommendedColors": []},
            {"Make": "Acme", "Model": "Hauler"},
            {"Make": "ACME", "Model": "rover", "Class": "/AcmePack/BP_Rover2.BP_Rover2_C"}]}"#;
        let v = from_json(raw).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].id.as_str(), v[0].class.as_str()), ("vehicle.acme.rover", "/AcmePack/BP_Rover2.BP_Rover2_C"));
        assert_eq!(index(&v), ["vehicle.acme.hauler", "vehicle.acme.rover"]);
        assert!(from_optional(None).unwrap().is_empty());
        assert!(from_json(b"{}").unwrap().is_empty());
    }

    #[test]
    fn bad_catalogs_are_refused() {
        assert!(from_json(b"not json").is_err());
        assert!(from_json(br#"{"Vehicles": [{"Make": "Acme"}]}"#).is_err());
        assert!(from_json(br#"{"Vehicles": [{"Make": "", "Model": "Rover"}]}"#).is_err());
        assert!(from_json(br#"{"Vehicles": [{"Make": "Big Co", "Model": "Rover"}]}"#).is_err());
    }

    #[test]
    fn ids_are_normalized() {
        assert_eq!(normalize("vehicle.acme.rover"), "vehicle.acme.rover");
        assert_eq!(normalize(" Acme.Rover "), "vehicle.acme.rover");
        assert!(is_vehicle_id("vehicle.acme.rover") && is_vehicle_id("vehicle.a.b.c"));
        for bad in ["acme.rover", "vehicle.acme", "vehicle..rover", "vehicle.acme.", "vehicle.Acme.rover"] {
            assert!(!is_vehicle_id(bad), "{bad}");
        }
    }
}
