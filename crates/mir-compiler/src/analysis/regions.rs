//! Optional world-overlap v1 input for project analysis.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RegionAnalysis {
    /// Fingerprint of the input with JSON object keys in canonical order.
    pub input_sha256: String,
    /// Feature name to the region or entity paths that require it.
    pub features: BTreeMap<String, BTreeSet<String>>,
    /// Maximum number of distinct instance IDs referenced by resident regions in a sample.
    pub peak_entities: usize,
    /// Maximum number of distinct resident regions in a sample.
    pub peak_regions: usize,
    pub occupancy: Vec<Occupancy>,
    /// Distinct slots needed by each independent static pool across samples.
    pub pool_peaks: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Occupancy {
    pub tick: u64,
    pub reserved: usize,
    pub active: usize,
    pub returning: usize,
    pub resident_regions: usize,
    pub pools: BTreeMap<String, usize>,
}

#[derive(Deserialize)]
struct World {
    version: u32,
    regions: BTreeMap<String, Region>,
    entities: BTreeMap<String, Entity>,
    ticks: Vec<Sample>,
}

#[derive(Deserialize)]
struct Region {
    features: BTreeSet<String>,
    refs: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Entity {
    #[serde(default)]
    pool: Option<String>,
    features: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Sample {
    tick: u64,
    visible: BTreeSet<String>,
    physics: BTreeSet<String>,
    remote: BTreeSet<String>,
    resident: BTreeSet<String>,
    owner: String,
    #[serde(default)]
    reserved: BTreeSet<String>,
    #[serde(default)]
    returning: BTreeSet<String>,
}

/// Report startup features from every region and its dependencies, and observed
/// residency from the supplied samples.
pub fn from_json(bytes: &[u8]) -> Result<RegionAnalysis, String> {
    let mut input: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| format!("Invalid world overlap: {error}"))?;
    input.sort_all_objects();
    let input_sha256 = super::super::hash_value(&("mir.world-overlap.v1", &input))?;
    let world: World =
        serde_json::from_value(input).map_err(|error| format!("Invalid world overlap: {error}"))?;
    if world.version != 1 {
        return Err(format!(
            "Unsupported world overlap version {}",
            world.version
        ));
    }

    let mut features = BTreeMap::<String, BTreeSet<String>>::new();
    let mut referenced_entities = BTreeSet::new();
    for (id, region) in &world.regions {
        for feature in &region.features {
            features
                .entry(feature.clone())
                .or_default()
                .insert(format!("regions/{id}"));
        }
        for entity in &region.refs {
            if !world.entities.contains_key(entity) {
                return Err(format!("Region {id} references unknown entity {entity}"));
            }
            referenced_entities.insert(entity);
        }
    }
    for id in referenced_entities {
        for feature in &world.entities[id].features {
            features
                .entry(feature.clone())
                .or_default()
                .insert(format!("entities/{id}"));
        }
    }

    let mut peak_entities = 0;
    let mut peak_regions = 0;
    let mut occupancy = Vec::new();
    let mut pool_peaks = BTreeMap::<String, usize>::new();
    for sample in &world.ticks {
        for id in sample
            .visible
            .iter()
            .chain(&sample.physics)
            .chain(&sample.remote)
            .chain(&sample.resident)
            .chain(std::iter::once(&sample.owner))
        {
            if !world.regions.contains_key(id) {
                return Err(format!(
                    "Tick {} references unknown region {id}",
                    sample.tick
                ));
            }
        }
        // During a handoff one ID can still appear in both resident lists.
        // Retirement takes precedence until the callback has finished.
        let mut ids = sample
            .resident
            .iter()
            .flat_map(|id| &world.regions[id].refs)
            .collect::<BTreeSet<_>>();
        ids.extend(&sample.reserved);
        ids.extend(&sample.returning);
        let mut pools = BTreeMap::<String, usize>::new();
        for id in &ids {
            let entity = world
                .entities
                .get(*id)
                .ok_or_else(|| format!("Tick {} references unknown entity {id}", sample.tick))?;
            let pool = entity.pool.as_deref().unwrap_or("entities");
            *pools.entry(pool.to_owned()).or_default() += 1;
            for feature in &entity.features {
                features
                    .entry(feature.clone())
                    .or_default()
                    .insert(format!("entities/{id}"));
            }
        }
        for (pool, count) in &pools {
            let high = pool_peaks.entry(pool.clone()).or_default();
            *high = (*high).max(*count);
        }
        let returning = sample.returning.len();
        let reserved = sample.reserved.difference(&sample.returning).count();
        occupancy.push(Occupancy {
            tick: sample.tick,
            reserved,
            active: ids.len() - reserved - returning,
            returning,
            resident_regions: sample.resident.len(),
            pools,
        });
        peak_entities = peak_entities.max(ids.len());
        peak_regions = peak_regions.max(sample.resident.len());
    }
    Ok(RegionAnalysis {
        input_sha256,
        features,
        peak_entities,
        peak_regions,
        occupancy,
        pool_peaks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OVERLAP: &[u8] = include_bytes!("../../../../docs/world-overlap.json");

    #[test]
    fn deduplicates_resident_instances_and_retains_hidden_features() {
        let report = from_json(OVERLAP).unwrap();
        assert_eq!((report.peak_entities, report.peak_regions), (1, 2));
        assert_eq!(
            report.features,
            BTreeMap::from([
                ("bloom".into(), BTreeSet::from(["regions/forest".into()])),
                (
                    "physics".into(),
                    BTreeSet::from(["entities/guard-01".into()])
                ),
            ])
        );
    }

    #[test]
    fn fingerprint_ignores_key_order_but_tracks_input_changes() {
        let a = br#"{"version":1,"regions":{"forest":{"refs":[],"features":["bloom"]}},"entities":{},"ticks":[]}"#;
        let b = br#"{"ticks":[],"entities":{},"regions":{"forest":{"features":["bloom"],"refs":[]}},"version":1}"#;
        assert_eq!(from_json(a).unwrap(), from_json(b).unwrap());
        let mut changed: serde_json::Value = serde_json::from_slice(OVERLAP).unwrap();
        changed["regions"]["forest"]["origin"][0] = 101.into();
        let changed = from_json(&serde_json::to_vec(&changed).unwrap()).unwrap();
        assert_ne!(
            from_json(OVERLAP).unwrap().input_sha256,
            changed.input_sha256
        );
    }

    #[test]
    fn rejects_unknown_versions_and_references() {
        let overlap: serde_json::Value = serde_json::from_slice(OVERLAP).unwrap();
        let mut changed = overlap.clone();
        changed["version"] = 2.into();
        assert!(
            from_json(&serde_json::to_vec(&changed).unwrap())
                .unwrap_err()
                .contains("version 2")
        );
        changed = overlap.clone();
        changed["regions"]["forest"]["refs"][0] = "missing-entity".into();
        assert!(
            from_json(&serde_json::to_vec(&changed).unwrap())
                .unwrap_err()
                .contains("unknown entity missing-entity")
        );
        changed = overlap;
        changed["ticks"][0]["resident"][0] = "missing-region".into();
        assert!(
            from_json(&serde_json::to_vec(&changed).unwrap())
                .unwrap_err()
                .contains("unknown region missing-region")
        );
    }
}
