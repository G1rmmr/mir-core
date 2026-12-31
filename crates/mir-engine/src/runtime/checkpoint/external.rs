//! Reuse the encoder's two buffers for an externally published replay. Decode
//! only the canonical envelope here. The compatibility reader handles all other
//! encodings and all ambiguous failures.
use super::*;
use serde::de::{Deserializer, SeqAccess, Visitor};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata<'a> {
    version: u32,
    generation: u64,
    game: &'a str,
    state_hash: &'a str,
}

struct Recording<'a> {
    runs: &'a str,
    ticks: u32,
}

struct Visit<F>(F);
impl<'de, F: FnMut(Run) -> bool> Visitor<'de> for Visit<F> {
    type Value = bool;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("checkpoint input runs")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<bool, A::Error> {
        let mut count = 0;
        while let Some(run) = seq.next_element()? {
            count += 1;
            if count > MAX_RUNS || !(self.0)(run) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Recording<'_> {
    fn visit(&self, f: impl FnMut(Run) -> bool) -> bool {
        let mut decoder = serde_json::Deserializer::from_str(self.runs);
        matches!(decoder.deserialize_seq(Visit(f)), Ok(true)) && decoder.end().is_ok()
    }
}

// None leaves the decision to the compatibility reader. In particular,
// escaped digest strings must not be mistaken for a mismatched checksum.
pub(super) fn verify_envelope(bytes: &[u8], scratch: &mut Vec<u8>) -> Option<bool> {
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return None;
    }
    let body = bytes.strip_prefix(br#"{"sha256":""#)?;
    let (digest, tail) = body.split_at_checked(64)?;
    if !digest.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let escaped = tail
        .strip_prefix(br#"","payload":""#)?
        .strip_suffix(br#""}"#)?;
    scratch.clear();
    let mut chars = escaped.iter().copied();
    while let Some(byte) = chars.next() {
        match byte {
            b'\\' => match chars.next()? {
                b @ (b'\\' | b'"') => scratch.push(b),
                _ => return None,
            },
            b'"' | 0..=31 => return None,
            _ => scratch.push(byte),
        }
    }
    Some(hex_digest(&Sha256::digest(&*scratch), &mut [0; 64]).as_bytes() == digest)
}

impl Encoder {
    /// True only for a definite checksum mismatch in a native slot. Use after
    /// a failed replacement, before any further read or encode. False includes
    /// unsupported representations and does not establish validity.
    pub fn slot_checksum_mismatch(&mut self) -> bool {
        verify_envelope(&self.output, &mut self.payload) == Some(false)
    }

    /// Read the generation of a canonical replay to order candidates. The
    /// recording and state hash still need validation before restoring it.
    pub fn replay_generation(&mut self, game: &str) -> Option<u64> {
        let record = unpack(&self.output, &mut self.payload)?;
        (matches!(record.version, VERSION | FRAME_VERSION)
            && record.game == game
            && record.generation > 0)
            .then_some(record.generation)
    }
}

fn unpack<'a>(
    bytes: &[u8],
    scratch: &'a mut Vec<u8>,
) -> Option<Checkpoint<&'a str, Recording<'a>>> {
    if !verify_envelope(bytes, scratch)? {
        return None;
    }
    // Only split the exact suffix written by encode_into. Deserialize the
    // metadata, count and complete array separately so serde never buffers a
    // nested raw JSON value. Every byte belongs to a token or a fixed delimiter.
    const TRACE: &str = r#","trace":{"runs":"#;
    let offset = std::str::from_utf8(scratch).ok()?.find(TRACE)?;
    scratch[offset] = b'}';
    let metadata: Metadata = serde_json::from_slice(&scratch[..=offset]).ok()?;
    let (runs, ticks) = std::str::from_utf8(&scratch[offset + TRACE.len()..])
        .ok()?
        .strip_suffix("}}")?
        .rsplit_once(r#","ticks":"#)?;
    Some(Checkpoint {
        version: metadata.version,
        generation: metadata.generation,
        game: metadata.game,
        state_hash: metadata.state_hash,
        trace: Recording {
            runs,
            ticks: serde_json::from_str(ticks).ok()?,
        },
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScalarHeader<'a> {
    version: u32,
    generation: u64,
    game: &'a str,
    scene: Uuid,
}

struct Scalars<'a> {
    project: &'a Project,
    destination: Option<&'a mut BTreeMap<Uuid, f64>>,
}

impl<'de> Visitor<'de> for Scalars<'_> {
    type Value = bool;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ordered progress variables")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(mut self, mut map: A) -> Result<bool, A::Error> {
        // The writer emits a BTreeMap. Checking keys in order rejects missing,
        // duplicated or unexpected entries without allocating a second map.
        for expected in self.project.settings.game_variables.keys() {
            let Some((key, value)) = map.next_entry::<&str, f64>()? else { return Ok(false) };
            if Uuid::try_parse(key).ok().as_ref() != Some(expected) || !crate::gameplay::valid_value(value) {
                return Ok(false);
            }
            if let Some(values) = &mut self.destination {
                let Some(slot) = values.get_mut(expected) else { return Ok(false) };
                *slot = value;
            }
        }
        Ok(map.next_key::<&str>()?.is_none())
    }
}

impl Encoder {
    /// Validate a canonical progress slot without building an owned document.
    /// Other layouts, schemas and variable orders go through the compatibility reader.
    pub fn scalar_generation(&mut self, project: &Project, game: &str) -> Option<u64> {
        self.read_scalars(project, game, None)
    }

    fn read_scalars(
        &mut self,
        project: &Project,
        game: &str,
        mut destination: Option<&mut Runtime>,
    ) -> Option<u64> {
        if !project.settings.save_game_progress || project.settings.save.is_some()
            || !verify_envelope(&self.output, &mut self.payload)?
        {
            return None;
        }
        const VALUES: &str = r#","values":"#;
        let offset = std::str::from_utf8(&self.payload).ok()?.find(VALUES)?;
        self.payload[offset] = b'}';
        let metadata: ScalarHeader = serde_json::from_slice(&self.payload[..=offset]).ok()?;
        let structured = !project.settings.state_tables.is_empty();
        let version = if structured { STRUCTURED_PROGRESS_VERSION } else { PROGRESS_VERSION };
        if metadata.version != version || metadata.game != game
            || metadata.generation == 0 || !project.scenes().any(|s| s.id == metadata.scene)
        {
            return None;
        }
        let values = self.payload[offset + VALUES.len()..].strip_suffix(b"}")?;
        let values = if structured {
            let (scalars, records) = std::str::from_utf8(values).ok()?.split_once(r#","records":"#)?;
            if !crate::game_state::read_records(
                records.as_bytes(), project,
                destination.as_deref_mut().map(|world| &mut world.gameplay.states),
                &mut self.table_keys,
            ) {
                return None;
            }
            scalars.as_bytes()
        } else {
            values
        };
        let mut decoder = serde_json::Deserializer::from_slice(values);
        let destination = destination.map(|world| &mut world.gameplay.values);
        if !decoder.deserialize_map(Scalars { project, destination }).ok()? {
            return None;
        }
        decoder.end().ok()?;
        self.progress_scene = metadata.scene;
        Some(metadata.generation)
    }
}

impl ReplayWorld {
    /// Stage values in the idle world and commit only after the entire slot
    /// matches the selected generation. The live session survives any failure.
    pub fn try_scalar_progress(
        &mut self,
        project: &Project,
        game: &str,
        generation: u64,
        live: &mut Runtime,
        encoder: &mut Encoder,
    ) -> bool {
        // A two-slot scan may reread the winning slot. Only trust the scene
        // selected from the final bytes, never metadata from the other slot.
        if !project.settings.save_game_progress
            || encoder.read_scalars(project, game, None) != Some(generation)
            || !self.reset_for_scene(project, live, encoder.progress_scene)
        {
            return false;
        }
        let world = self.0.as_mut();
        if encoder.read_scalars(project, game, Some(world)) != Some(generation) {
            return false;
        }
        std::mem::swap(live, world);
        true
    }
}

impl ReplayWorld {
    /// Verify an external replay against the spare world without changing
    /// the live session or its recording.
    pub fn verify_replacement(
        &mut self,
        project: &Project,
        game: &str,
        live: &mut Runtime,
        encoder: &mut Encoder,
    ) -> bool {
        self.read_replacement(project, game, 1, live, None, encoder).is_some()
    }

    /// Try a complete replacement read by Encoder::read_slot. The existing
    /// recording and live world are retained until replay and state verification
    /// succeed. Unsupported or ambiguous input falls back to the normal loader.
    pub fn try_replacement(
        &mut self,
        project: &Project,
        game: &str,
        minimum_generation: u64,
        live: &mut Runtime,
        trace: &mut Trace,
        encoder: &mut Encoder,
    ) -> Option<(u64, ReplayPoint)> {
        self.read_replacement(project, game, minimum_generation, live, Some(trace), encoder)
    }

    fn read_replacement(
        &mut self,
        project: &Project,
        game: &str,
        minimum_generation: u64,
        live: &mut Runtime,
        trace: Option<&mut Trace>,
        encoder: &mut Encoder,
    ) -> Option<(u64, ReplayPoint)> {
        if project.settings.save_game_progress { return None; }
        let mut scratch = std::mem::take(&mut encoder.payload);
        let result = (|| {
            let record = unpack(&encoder.output, &mut scratch)?;
            if !matches!(record.version, VERSION | FRAME_VERSION)
                || record.game != game
                || record.generation == 0
                || record.generation < minimum_generation
                || record.trace.ticks > MAX_TICKS
                || trace.as_ref().is_some_and(|trace| trace.runs.capacity() < MAX_RUNS)
            {
                return None;
            }
            let mut ticks = 0;
            let actions = project.settings.bindings.custom_actions().count();
            if !record.trace.visit(|run| {
                (record.version == FRAME_VERSION || !matches!(run.action, Action::Frame(_)))
                    && Trace::validate_run(&run, &mut ticks, record.trace.ticks, actions).is_ok()
            }) || ticks != record.trace.ticks
                || !self.reset_for(project, live)
            {
                return None;
            }
            let mut runs = 0;
            let mut repeat = 0;
            if !record.trace.visit(|run| {
                runs += 1;
                repeat = run.repeat;
                Trace::play_runs(&mut self.0, std::slice::from_ref(&run), run.repeat).is_ok()
            }) {
                return None;
            }
            let state = encoder.replay_state(&self.0).ok()?;
            if hex_digest(&state, &mut [0; 64]) != record.state_hash {
                return None;
            }
            if let Some(trace) = trace {
                // Same immutable bytes and the same parser as the validation pass.
                // Avoid keeping a second MAX_RUNS allocation for the session.
                trace.runs.clear();
                assert!(record.trace.visit(|run| {
                    trace.runs.push(run);
                    true
                }));
                trace.ticks = ticks;
                std::mem::swap(live, &mut self.0);
            }
            Some((
                record.generation,
                ReplayPoint {
                    state,
                    ticks,
                    runs,
                    repeat,
                },
            ))
        })();
        encoder.payload = scratch;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_progress_is_verified_before_swapping_the_spare_world() {
        let mut project = Project::new("Scalar".into(), "empty").unwrap();
        project.settings.save_game_progress = true;
        let id = Uuid::new_v4();
        project.settings.game_variables.insert(id, crate::gameplay::Variable {
            name: "Score".into(), initial: 3.5,
        });
        let game = game_id(&project).unwrap();
        let mut source = Runtime::new(&project).unwrap();
        *source.gameplay.values.get_mut(&id).unwrap() = -12.25;
        let mut encoder = Encoder::new(&project);
        let bytes = encoder.encode(&game, 7, &Trace::default(), &source).unwrap().to_vec();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        let sample = allocation_counter::measure(|| {
            encoder.read_slot(&bytes[..]).unwrap();
            assert_eq!(encoder.scalar_generation(&project, &game), Some(7));
            assert!(!spare.try_scalar_progress(&project, "wrong", 7, &mut live, &mut encoder));
            assert!(!spare.try_scalar_progress(&project, &game, 8, &mut live, &mut encoder));
            assert_eq!(live.game_variable(id), Some(3.5));
            assert!(spare.try_scalar_progress(&project, &game, 7, &mut live, &mut encoder));
        });
        assert_eq!(sample.count_total, 0);
        assert_eq!(live.game_variable(id), Some(-12.25));
        let (_, _, ordinary) = restore(&project, &game, &bytes).unwrap();
        assert_eq!(state_hash(&live).unwrap(), state_hash(&ordinary).unwrap());
    }

    #[test]
    fn restored_table_rows_refresh_the_script_view_after_multiple_swaps() {
        use crate::game_state::{Address, Field, Table, Value};
        let address = Address {
            table: Uuid::new_v4(),
            row: Uuid::new_v4(),
            field: Uuid::new_v4(),
        };
        for selected in [false, true] {
            let mut project = Project::new("Inventory".into(), "empty").unwrap();
            project.settings.state_tables.insert(address.table, Table {
                name: "Bag".into(),
                capacity: 2,
                fields: vec![Field {
                    id: address.field, name: "Count".into(), default: Value::Integer(0),
                }],
                initial_rows: [address.row].into_iter().collect(),
            });
            if selected {
                project.settings.save = Some(serde_json::from_value(serde_json::json!({
                    "version": 1, "tables": [address.table],
                })).unwrap());
            } else {
                project.settings.save_game_progress = true;
            }
            let game = game_id(&project).unwrap();
            let mut source = Runtime::new(&project).unwrap();
            let mut live = Runtime::new(&project).unwrap();
            live.prepare_deployment().unwrap();
            live.refresh_state_view();
            let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
            let mut encoder = Encoder::new(&project);
            let trace = Trace::default();
            let sample = allocation_counter::measure(|| {
                for generation in 1..=3 {
                    let value = Value::Integer(generation as i32);
                    source.gameplay.states.write(address, value).unwrap();
                    encoder.encode(&game, generation, &trace, &source).unwrap();
                    if selected {
                        assert_eq!(encoder.schema_generation(&project), Some(generation));
                        assert!(spare.try_schema_progress(&project, generation, &mut live, &mut encoder));
                    } else {
                        assert_eq!(encoder.scalar_generation(&project, &game), Some(generation));
                        assert!(spare.try_scalar_progress(&project, &game, generation, &mut live, &mut encoder));
                    }
                    live.refresh_state_view();
                    assert_eq!(live.game_state(address), Some(value));
                    assert_eq!(live.gameplay.read.game_state(address), Some(value));
                }
            });
            assert_eq!(sample.count_total, 0, "selected={selected}");
        }
    }

    #[test]
    fn external_checkpoint_is_transactional_and_reuses_storage() {
        let project = Project::new("External".into(), "empty").unwrap();
        let game = game_id(&project).unwrap();
        let mut source = Runtime::new(&project).unwrap();
        let mut incoming = Trace::default();
        let empty = encode(&game, 6, &incoming, &source).unwrap();
        let frame = source.input_frame(&Input::default());
        for _ in 0..3 {
            incoming.record(Action::Frame(frame)).unwrap();
            source.step_frame(1. / 60., &frame);
        }
        incoming.record(Action::ToggleDebug).unwrap();
        source.toggle_debug();
        let bytes = encode(&game, 7, &incoming, &source).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut storage = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut trace = Trace::default();
        trace.reserve_recording_capacity();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        for (generation, data) in [(6, &empty), (7, &bytes)] {
            let sample = allocation_counter::measure(|| {
                encoder.read_slot(&data[..]).unwrap();
                assert!(
                    storage
                        .try_replacement(
                            &project,
                            &game,
                            generation,
                            &mut live,
                            &mut trace,
                            &mut encoder
                        )
                        .is_some()
                );
            });
            eprintln!("external {generation} {sample:?}");
            assert_eq!(sample.count_total, 0);
            assert_eq!(
                encoder.encode(&game, generation, &trace, &live).unwrap(),
                data
            );
        }
        let expected = state_hash(&source).unwrap();
        let mut invalid = Vec::new();
        encode_into(
            &mut Vec::new(),
            &mut invalid,
            &game,
            8,
            &Trace::default(),
            &[0; 32],
        )
        .unwrap();
        let mut corrupt = bytes.clone();
        corrupt[16] ^= 1;
        for (data, id) in [
            (&invalid[..], &game[..]),
            (&bytes[..], "other"),
            (&corrupt[..], &game[..]),
            (&bytes[..20], &game[..]),
            (&empty[..], &game[..]),
        ] {
            let sample = allocation_counter::measure(|| {
                encoder.read_slot(data).unwrap();
                assert!(
                    storage
                        .try_replacement(&project, id, 7, &mut live, &mut trace, &mut encoder)
                        .is_none()
                );
            });
            assert_eq!(sample.count_total, 0);
            assert!(live.options.debug);
            assert_eq!(state_hash(&live).unwrap(), expected);
            assert_eq!(encoder.encode(&game, 7, &trace, &live).unwrap(), bytes);
        }
    }
}
