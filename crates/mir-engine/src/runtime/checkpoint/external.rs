//! Read external checkpoints in the encoder's prepared buffers. Layouts
//! that require migration or ambiguous failures retain the compatibility loader.
mod inputs;
pub(in crate::runtime) mod json;

use super::*;
use crate::input::Bindings;

struct Recording<'a> {
    runs: &'a [u8],
    ticks: Option<u32>,
}

impl Recording<'_> {
    fn visit(&self, version: u32, bindings: &Bindings, mut run: impl FnMut(Run) -> bool) -> bool {
        if version == 1 {
            return self.visit_legacy_inputs(bindings, run);
        }
        let mut count = 0;
        json::array(self.runs, |raw| {
            count += 1;
            if count > MAX_RUNS {
                return None;
            }
            let [repeat, action] = json::fields(raw, [b"repeat", b"action"])?;
            let repeat = serde_json::from_slice(repeat).ok()?;
            let action = if let Some([op, input]) = json::fields(action, [b"op", b"input"])
                && json::fixed_string(op, &mut [0; 32]) == Some("tick")
            {
                inputs::read(input, bindings, false)?.0
            } else {
                let decoded = serde_json::from_slice(action).ok()?;
                if version != FRAME_VERSION && matches!(decoded, Action::Frame(_)) {
                    return None;
                }
                decoded
            };
            run(Run { repeat, action }).then_some(())
        }).is_some()
    }

    fn visit_legacy_inputs(&self, bindings: &Bindings, mut run: impl FnMut(Run) -> bool) -> bool {
        // V1 stores an input per tick. Keep the original name sequence when
        // deciding whether ticks can share a run, even if they map to the same actions.
        let mut pending: Option<(Run, Option<&[u8]>)> = None;
        let mut count = 0;
        let mut ticks = 0;
        json::array(self.runs, |raw| {
            ticks += 1;
            if ticks > MAX_TICKS {
                return None;
            }
            let (action, names) = inputs::read(raw, bindings, true)?;
            if let Some((last, previous_names)) = &mut pending
                && last.action == action
                && inputs::same_names(*previous_names, names)
            {
                last.repeat += 1;
                return Some(());
            }
            count += 1;
            if count > MAX_RUNS || pending.take().is_some_and(|(previous, _)| !run(previous)) {
                return None;
            }
            pending = Some((Run { repeat: 1, action }, names));
            Some(())
        }).is_some() && pending.is_none_or(|(last, _)| run(last))
    }
}

// None leaves the decision to the compatibility reader. Classify a checksum
// mismatch only after successfully decoding a complete envelope.
pub(super) fn verify_envelope(bytes: &[u8], scratch: &mut Vec<u8>) -> Option<bool> {
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return None;
    }
    let [digest, payload] = json::fields(bytes, [b"sha256", b"payload"])?;
    let digest = digest_bytes(digest)?;
    scratch.clear();
    json::unescape(payload, |part| {
        scratch.extend_from_slice(part);
        Some(())
    })?;
    Some(hex_digest(&Sha256::digest(&*scratch), &mut [0; 64]).as_bytes() == digest)
}

fn digest_bytes(raw: &[u8]) -> Option<[u8; 64]> {
    let mut bytes = [0; 64];
    let text = json::fixed_string(raw, &mut bytes)?;
    (text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(bytes)
}

impl Encoder {
    /// True only for a definite checksum mismatch in a native slot. Use after
    /// a failed replacement, before any further read or encode. False includes
    /// unsupported representations and does not establish validity.
    pub fn slot_checksum_mismatch(&mut self) -> bool {
        verify_envelope(&self.output, &mut self.payload) == Some(false)
    }

    /// Read the generation of a replay to order candidates. The
    /// recording and state hash still need validation before restoring it.
    pub fn replay_generation(&mut self, game: &str) -> Option<u64> {
        let record = unpack(&self.output, &mut self.payload)?;
        (matches!(record.version, 1 | VERSION | FRAME_VERSION)
            && record.game == game.as_bytes()
            && record.generation > 0)
            .then_some(record.generation)
    }
}

fn unpack<'a>(
    bytes: &[u8],
    scratch: &'a mut Vec<u8>,
) -> Option<Checkpoint<[u8; 64], Recording<'a>>> {
    if !verify_envelope(bytes, scratch)? {
        return None;
    }
    if let Some([version, generation, game, inputs]) =
        json::fields(scratch, [b"version", b"generation", b"game", b"inputs"])
    {
        if serde_json::from_slice::<u32>(version).ok()? != 1 {
            return None;
        }
        return Some(Checkpoint {
            version: 1,
            generation: serde_json::from_slice(generation).ok()?,
            game: digest_bytes(game)?,
            state_hash: [0; 64], // V1 predates replay hashes.
            trace: Recording { runs: inputs, ticks: None },
        });
    }
    let [version, generation, game, state_hash, trace] =
        json::fields(scratch, [b"version", b"generation", b"game", b"state_hash", b"trace"])?;
    let version = serde_json::from_slice::<u32>(version).ok()?;
    if !matches!(version, VERSION | FRAME_VERSION) {
        return None;
    }
    let [runs, ticks] = json::fields(trace, [b"runs", b"ticks"])?;
    Some(Checkpoint {
        version,
        generation: serde_json::from_slice(generation).ok()?,
        game: digest_bytes(game)?,
        state_hash: digest_bytes(state_hash)?,
        trace: Recording {
            runs,
            ticks: Some(serde_json::from_slice(ticks).ok()?),
        },
    })
}

fn read_variables(
    bytes: &[u8],
    project: &Project,
    mut destination: Option<&mut BTreeMap<Uuid, f64>>,
    keys: &mut Vec<Uuid>,
) -> Option<()> {
    let expected = &project.settings.game_variables;
    if keys.capacity() < expected.len() {
        return None;
    }
    keys.clear();
    json::object(bytes, expected.len(), |key, raw| {
        let id = Uuid::try_parse(key).ok()?;
        let value: f64 = serde_json::from_slice(raw).ok()?;
        if !expected.contains_key(&id) || !crate::gameplay::valid_value(value) {
            return None;
        }
        if let Some(values) = &mut destination {
            *values.get_mut(&id)? = value;
        }
        keys.push(id);
        Some(())
    })?;
    keys.sort_unstable();
    keys.iter().eq(expected.keys()).then_some(())
}

impl Encoder {
    /// Validate a progress slot without building an owned document.
    /// Unsupported schemas go through the compatibility reader.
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
        let structured = !project.settings.state_tables.is_empty();
        let (version, generation, owner, scene, values, records) = if structured {
            let [version, generation, owner, scene, values, records] = json::fields(
                &self.payload, [b"version", b"generation", b"game", b"scene", b"values", b"records"],
            )?;
            (version, generation, owner, scene, values, Some(records))
        } else {
            let [version, generation, owner, scene, values] =
                json::fields(&self.payload, [b"version", b"generation", b"game", b"scene", b"values"])?;
            (version, generation, owner, scene, values, None)
        };
        let version: u32 = serde_json::from_slice(version).ok()?;
        let generation: u64 = serde_json::from_slice(generation).ok()?;
        let scene: Uuid = serde_json::from_slice(scene).ok()?;
        let expected = if structured { STRUCTURED_PROGRESS_VERSION } else { PROGRESS_VERSION };
        if version != expected || digest_bytes(owner)? != game.as_bytes()
            || generation == 0 || !project.scenes().any(|candidate| candidate.id == scene)
        {
            return None;
        }
        if let Some(records) = records
            && !crate::game_state::read_records(
                records, project,
                destination.as_deref_mut().map(|world| &mut world.gameplay.states),
                &mut self.table_keys,
            )
        {
            return None;
        }
        read_variables(
            values, project, destination.map(|world| &mut world.gameplay.values), &mut self.table_keys,
        )?;
        self.progress_scene = scene;
        Some(generation)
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
            if !matches!(record.version, 1 | VERSION | FRAME_VERSION)
                || record.game != game.as_bytes()
                || record.generation == 0
                || record.generation < minimum_generation
                || record.trace.ticks.is_some_and(|n| n > MAX_TICKS)
                || trace.as_ref().is_some_and(|trace| trace.runs.capacity() < MAX_RUNS)
            {
                return None;
            }
            let mut ticks = 0;
            let bindings = &project.settings.bindings;
            let actions = bindings.custom_actions().count();
            if !record.trace.visit(record.version, bindings, |run| {
                Trace::validate_run(&run, &mut ticks, record.trace.ticks.unwrap_or(MAX_TICKS), actions).is_ok()
            }) || record.trace.ticks.is_some_and(|n| n != ticks)
                || !self.reset_for(project, live)
            {
                return None;
            }
            let mut runs = 0;
            let mut repeat = 0;
            if !record.trace.visit(record.version, bindings, |run| {
                runs += 1;
                repeat = run.repeat;
                Trace::play_runs(&mut self.0, std::slice::from_ref(&run), run.repeat).is_ok()
            }) {
                return None;
            }
            let state = encoder.replay_state(&self.0).ok()?;
            if record.version != 1 && hex_digest(&state, &mut [0; 64]).as_bytes() != record.state_hash {
                return None;
            }
            if let Some(trace) = trace {
                // Same immutable bytes and the same parser as the validation pass.
                // Avoid keeping a second MAX_RUNS allocation for the session.
                trace.runs.clear();
                assert!(record.trace.visit(record.version, bindings, |run| {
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
    fn formatted_progress_reuses_storage_and_rejects_duplicate_variables() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let mut project = Project::new("Formatted progress".into(), "empty").unwrap();
        project.settings.save_game_progress = true;
        for (id, name) in [(first, "First"), (second, "Second")] {
            project.settings.game_variables.insert(
                id, crate::gameplay::Variable { name: name.into(), initial: 0. },
            );
        }
        let game = game_id(&project).unwrap();
        let scene = project.scene.id;
        let payload = |variables: String| format!(
            "{{\"va\\u006cues\":{{{variables}}},\"game\":\"{game}\",\"scene\":\"{scene}\",\n \"generation\":3,\"version\":3}}"
        );
        let first_escaped = format!("\\u0030{}", &first.to_string()[1..]);
        let valid = payload(format!("\"{second}\":32,\"{first_escaped}\":17"));
        let duplicate = payload(format!("\"{first}\":17,\"{first_escaped}\":32"));
        let envelope = |text: &str| {
            let digest = sha(text.as_bytes());
            format!(" {{\"payload\":{}, \"sha256\":\"{digest}\"}} ", serde_json::to_string(text).unwrap())
        };
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut spare = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        let valid = envelope(&valid);
        encoder.read_slot(valid.as_bytes()).unwrap();
        let sample = allocation_counter::measure(|| {
            assert!(spare.try_scalar_progress(&project, &game, 3, &mut live, &mut encoder));
            assert_eq!(live.game_variable(first), Some(17.));
            assert_eq!(live.game_variable(second), Some(32.));
        });
        assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
        let duplicate = envelope(&duplicate);
        encoder.read_slot(duplicate.as_bytes()).unwrap();
        assert!(!spare.try_scalar_progress(&project, &game, 3, &mut live, &mut encoder));
        assert!(!encoder.slot_checksum_mismatch());
        assert_eq!(live.game_variable(first), Some(17.));
        assert_eq!(live.game_variable(second), Some(32.));
    }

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
    fn legacy_ticks_match_owned_restore_without_an_input_array() {
        let project = Project::new("Legacy".into(), "empty").unwrap();
        let game = game_id(&project).unwrap();
        let moved = Input { move_x: 2., ..Input::default() };
        let payload = serde_json::json!({
            "inputs": [moved, moved, Input::default()], "game": game, "generation": 4, "version": 1
        }).to_string();
        let bytes = serde_json::to_vec(&Envelope { sha256: sha(payload.as_bytes()), payload }).unwrap();
        let (_, expected, cold) = restore(&project, &game, &bytes).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut storage = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut trace = Trace::default();
        trace.reserve_recording_capacity();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        let sample = allocation_counter::measure(|| {
            encoder.read_slot(&bytes[..]).unwrap();
            assert_eq!(encoder.replay_generation(&game), Some(4));
            assert!(storage.try_replacement(
                &project, &game, 4, &mut live, &mut trace, &mut encoder,
            ).is_some());
        });
        assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
        assert_eq!(encode(&game, 4, &trace, &live).unwrap(), encode(&game, 4, &expected, &cold).unwrap());
    }

    #[test]
    fn named_legacy_inputs_restore_and_reopen_with_the_same_state() {
        let mut project = Project::new("Named replay".into(), "empty").unwrap();
        project.settings.bindings.add("Map").unwrap();
        project.settings.bindings.add("문열기").unwrap();
        let game = game_id(&project).unwrap();
        let input = Input {
            move_x: 1.,
            actions: vec!["문열기".into(), "Map".into(), "Map".into()],
            ..Input::default()
        };
        let mut source = Runtime::new(&project).unwrap();
        let mut recording = Trace::default();
        for _ in 0..2 {
            recording.record(Action::Tick(input.clone())).unwrap();
            source.step(1. / 60., input.clone());
        }
        let payload = serde_json::json!({
            "inputs": [input, input], "game": game, "generation": 4, "version": 1
        }).to_string();
        let legacy = serde_json::to_vec(&Envelope { sha256: sha(payload.as_bytes()), payload }).unwrap();
        let named = encode(&game, 4, &recording, &source).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut storage = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut trace = Trace::default();
        trace.reserve_recording_capacity();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        for (version, bytes) in [(1, legacy), (2, named)] {
            let Envelope { payload, .. }: Envelope = serde_json::from_slice(&bytes).unwrap();
            let payload = payload.replace("\"Map\"", r#""M\u0061p""#);
            let bytes = serde_json::to_vec(&Envelope {
                sha256: sha(payload.as_bytes()), payload: payload.clone(),
            }).unwrap();
            let (_, _, original) = restore(&project, &game, &bytes).unwrap();
            let mut restored = false;
            let sample = allocation_counter::measure(|| {
                encoder.read_slot(&bytes[..]).unwrap();
                assert_eq!(encoder.replay_generation(&game), Some(4));
                restored = storage.try_replacement(
                    &project, &game, 4, &mut live, &mut trace, &mut encoder,
                ).is_some();
            });
            eprintln!("named replay V{version}: {} calls, {} bytes", sample.count_total, sample.bytes_total);
            assert!(restored);
            assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
            assert_eq!(live.last_input(), original.last_input());
            let expected = state_hash(&original).unwrap();
            assert_eq!(state_hash(&live).unwrap(), expected);
            let rewritten = encoder.encode(&game, 5, &trace, &live).unwrap().to_vec();
            let envelope: Envelope = serde_json::from_slice(&rewritten).unwrap();
            let header: Header = serde_json::from_str(&envelope.payload).unwrap();
            assert_eq!(header.version, FRAME_VERSION);
            let (generation, _, reopened) = restore(&project, &game, &rewritten).unwrap();
            assert_eq!(generation, 5);
            assert_eq!(reopened.last_input(), original.last_input());
            assert_eq!(state_hash(&reopened).unwrap(), expected);
            let forged = envelope.payload.replacen("\"version\":5", "\"version\":2", 1);
            assert_ne!(forged, envelope.payload);
            let forged = serde_json::to_vec(&Envelope {
                sha256: sha(forged.as_bytes()), payload: forged,
            }).unwrap();
            let sample = allocation_counter::measure(|| {
                encoder.read_slot(&forged[..]).unwrap();
                assert!(storage.try_replacement(
                    &project, &game, 5, &mut live, &mut trace, &mut encoder,
                ).is_none());
            });
            assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
            assert_eq!(encoder.encode(&game, 5, &trace, &live).unwrap(), rewritten);

        }
    }


    #[test]
    fn unbound_legacy_inputs_restore_in_prepared_storage() {
        let mut project = Project::new("Unbound replay".into(), "empty").unwrap();
        project.settings.bindings.add("Map").unwrap();
        let game = game_id(&project).unwrap();
        let unknown = "🌊".repeat(120);
        let mixed = Input {
            move_x: 1.,
            actions: vec![unknown.clone(), "Map".into(), "unknown".into()],
            ..Input::default()
        };
        let unbound = Input {
            actions: vec!["unknown".into(), "jump".into()],
            ..Input::default()
        };
        let source_inputs = [mixed.clone(), mixed.clone(), unbound.clone(), Input::default()];
        let payload = serde_json::json!({
            "inputs": source_inputs, "game": game, "generation": 4, "version": 1
        }).to_string().replacen("\"unknown\"", r#""unkn\u006fwn""#, 1);
        let legacy = serde_json::to_vec(&Envelope { sha256: sha(payload.as_bytes()), payload }).unwrap();

        let mut source = Runtime::new(&project).unwrap();
        let mut recording = Trace::default();
        for input in source_inputs {
            recording.record(Action::Tick(input.clone())).unwrap();
            source.step(1. / 60., input);
        }
        let named = encode(&game, 4, &recording, &source).unwrap();
        let mut live = Runtime::new(&project).unwrap();
        live.prepare_deployment().unwrap();
        let mut storage = ReplayWorld::prepare(&project).unwrap().unwrap();
        let mut trace = Trace::default();
        trace.reserve_recording_capacity();
        let mut encoder = Encoder::new(&project);
        encoder.prepare_worlds(&live);
        for (version, bytes) in [(1, legacy), (2, named)] {
            let (generation, original_trace, original) = restore(&project, &game, &bytes).unwrap();
            let sample = allocation_counter::measure(|| {
                encoder.read_slot(&bytes[..]).unwrap();
                assert!(storage.try_replacement(
                    &project, &game, generation, &mut live, &mut trace, &mut encoder,
                ).is_some());
            });
            eprintln!("unbound replay V{version}: {} calls, {} bytes", sample.count_total, sample.bytes_total);
            assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
            assert_eq!(trace.runs.len(), original_trace.runs.len());
            assert_eq!(trace.runs[0].repeat, 2);
            assert_eq!(trace.runs[1].repeat, 1);
            assert_eq!(trace.runs[2].repeat, 1);
            let expected = state_hash(&original).unwrap();
            assert_eq!(state_hash(&live).unwrap(), expected);
            let rewritten = encoder.encode(&game, 5, &trace, &live).unwrap().to_vec();
            let (generation, reopened_trace, reopened) = restore(&project, &game, &rewritten).unwrap();
            assert_eq!(generation, 5);
            assert_eq!(reopened_trace.runs.len(), original_trace.runs.len());
            assert_eq!(state_hash(&reopened).unwrap(), expected);
            // Check every input prefix so an inadvertently discarded bound action
            // cannot be hidden by a final tick that has no held actions.
            for tick in 1..=trace.ticks {
                let old = original_trace.replay_until(&project, tick, false).unwrap();
                let new = reopened_trace.replay_until(&project, tick, false).unwrap();
                assert_eq!(old.last_input(), new.last_input());
            }

            // A malformed escape near the end of a long discarded name is
            // still invalid and must not replace the verified recording.
            let envelope: Envelope = serde_json::from_slice(&bytes).unwrap();
            let invalid = envelope.payload.replace(&unknown, &format!("{unknown}\\uD800"));
            assert_ne!(envelope.payload, invalid);
            let invalid = serde_json::to_vec(&Envelope {
                sha256: sha(invalid.as_bytes()),
                payload: invalid,
            }).unwrap();
            let sample = allocation_counter::measure(|| {
                encoder.read_slot(&invalid[..]).unwrap();
                assert!(storage.try_replacement(
                    &project, &game, 4, &mut live, &mut trace, &mut encoder,
                ).is_none());
            });
            assert_eq!((sample.count_total, sample.bytes_total), (0, 0));
            assert!(restore(&project, &game, &invalid).is_err());
            assert_eq!(encoder.encode(&game, 5, &trace, &live).unwrap(), rewritten);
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
