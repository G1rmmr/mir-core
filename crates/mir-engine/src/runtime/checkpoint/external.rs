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
fn verify_envelope(bytes: &[u8], scratch: &mut Vec<u8>) -> Option<bool> {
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

impl ReplayWorld {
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
        let mut scratch = std::mem::take(&mut encoder.payload);
        let result = (|| {
            let record = unpack(&encoder.output, &mut scratch)?;
            if !matches!(record.version, VERSION | FRAME_VERSION)
                || record.game != game
                || record.generation == 0
                || record.generation < minimum_generation
                || record.trace.ticks > MAX_TICKS
                || trace.runs.capacity() < MAX_RUNS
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
            if !record.trace.visit(|run| {
                Trace::play_runs(&mut self.0, std::slice::from_ref(&run), run.repeat).is_ok()
            }) {
                return None;
            }
            let state = encoder.replay_state(&self.0).ok()?;
            if hex_digest(&state, &mut [0; 64]) != record.state_hash {
                return None;
            }
            // Same immutable bytes and the same parser as the validation pass.
            // Avoid keeping a second MAX_RUNS allocation for the session.
            trace.runs.clear();
            assert!(record.trace.visit(|run| {
                trace.runs.push(run);
                true
            }));
            trace.ticks = ticks;
            std::mem::swap(live, &mut self.0);
            Some((
                record.generation,
                ReplayPoint {
                    state,
                    ticks,
                    runs: trace.runs.len(),
                    repeat: trace.runs.last().map_or(0, |run| run.repeat),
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
