//! End-to-end checks for exposure boundaries and the next-tick dispatch queue.
use super::{Runtime, checkpoint, events::Event};
use crate::{
    Entity, Project,
    animation::{AnimationAsset, AnimationSet, Condition, State, Transition},
    authoring::{FrameClip, FrameExposure},
    input::InputFrame,
    texture::TextureAsset,
};
use uuid::Uuid;

fn walkers(count: usize) -> Project {
    let mut p = Project::new("Exposure events".into(), "empty").unwrap();
    let image = Uuid::from_u128(10);
    let asset = Uuid::from_u128(11);
    let png = include_bytes!("../../tests/fixtures/sprite.png");
    p.textures.insert(
        image,
        TextureAsset::from_png("walk.png".into(), png).unwrap(),
    );
    let clip = FrameClip {
        looping: true,
        exposures_v1: [("a", 1), ("b", 2), ("c", 1)]
            .map(|(name, ticks)| {
                p.events.insert(name.into(), Default::default());
                let mut key = FrameExposure::new(image, ticks, [2, 2]);
                key.event = Some(name.into());
                key
            })
            .into(),
        ..Default::default()
    };
    p.animation_assets.insert(
        asset,
        AnimationAsset {
            name: "Walk".into(),
            set: AnimationSet::new("Walk".into(), Some(clip), None),
        },
    );
    for i in 0..count {
        let mut e = Entity::sprite("Walker", [0.; 3], [1.; 3], [1.; 4]);
        e.id = Uuid::from_u128(100 + i as u128);
        e.animation_asset = Some(asset);
        p.scene.entities.push(e);
    }
    p
}

fn sends(events: &[Event]) -> Vec<(Uuid, u16)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::User {
                sender,
                event,
                target: None,
                ..
            } => Some((*sender, *event)),
            _ => None,
        })
        .collect()
}

#[test]
fn exposure_events_are_dispatched_once_per_sender_on_the_next_tick() {
    let p = walkers(2);
    for (scale, ticks) in [
        (0, ["", "", "", ""]),
        (500, ["a", "b", "", ""]),
        (1000, ["ab", "", "c", "a"]),
        (4000, ["abca", "bca", "bca", "bca"]),
    ] {
        let mut rt = Runtime::new(&p).unwrap();
        rt.time.set_scale(scale);
        let mut previous = vec![];
        for names in ticks {
            rt.step_frame(1. / 60., &InputFrame::default());
            let expected = p
                .scene
                .entities
                .iter()
                .flat_map(|e| names.bytes().map(move |c| (e.id, u16::from(c - b'a'))))
                .collect::<Vec<_>>();
            assert_eq!(sends(&rt.events.dispatch), previous);
            let _ = rt.snapshot();
            let _ = rt.presentation_snapshot();
            assert_eq!(sends(rt.events.current()), expected, "scale={scale}");
            previous = expected;
        }
        rt.time.set_scale(0);
        rt.step_frame(1. / 60., &InputFrame::default());
        assert_eq!(sends(&rt.events.dispatch), previous);
        assert!(sends(rt.events.current()).is_empty());
        rt.time.set_scale(1000);
        rt.step_frame(1. / 60., &InputFrame::default());
        assert_eq!(
            sends(rt.events.current()).len(),
            if scale == 0 { 4 } else { 2 }
        );
    }
}

#[test]
fn exposure_events_finish_transition_checkpoint_and_overflow() {
    let mut p = walkers(1);
    let set = &mut p.animation_assets.values_mut().next().unwrap().set;
    set.states[0].clip.looping = false;
    let mut end = State::new("End".into());
    end.clip.looping = false;
    end.clip
        .exposures_v1
        .push(set.states[0].clip.exposures_v1[1].clone());
    set.states[0].transitions.push(Transition {
        target: end.id,
        enabled: true,
        condition: Condition::Finished,
    });
    set.states.push(end);
    let mut rt = Runtime::new(&p).unwrap();
    let mut trace = checkpoint::Trace::default();
    let game = checkpoint::game_id(&p).unwrap();
    for expected in ["ab", "", "c", "b", "", "", ""] {
        trace
            .record(checkpoint::Action::Tick(Default::default()))
            .unwrap();
        rt.step(1. / 60., Default::default());
        let actual = sends(rt.events.current());
        assert_eq!(
            actual
                .iter()
                .map(|(_, i)| char::from(b'a' + *i as u8))
                .collect::<String>(),
            expected
        );
        let bytes = checkpoint::encode(&game, 1, &trace, &rt).unwrap();
        let (_, _, mut restored) = checkpoint::restore(&p, &game, &bytes).unwrap();
        restored.step(1. / 60., Default::default());
        assert_eq!(sends(&restored.events.dispatch), actual);
    }
    let mut rt = Runtime::new(&walkers(crate::MAX_USER_EVENTS_PER_TICK / 4 + 1)).unwrap();
    rt.time.set_scale(4000);
    rt.step(1. / 60., Default::default());
    assert_eq!(
        sends(rt.events.current()).len(),
        crate::MAX_USER_EVENTS_PER_TICK
    );
    assert_eq!(rt.events.dropped_user_events(), 4);
}

#[test]
fn exposure_event_declarations_and_package_capabilities() {
    use crate::package::*;
    let mut p = walkers(1);
    p.validate().unwrap();
    let plain = FrameExposure::new(Uuid::new_v4(), 1, [2, 2]);
    assert!(serde_json::to_value(&plain).unwrap().get("event").is_none());
    let saved = serde_json::to_vec(&p).unwrap();
    let reopened: Project = serde_json::from_slice(&saved).unwrap();
    assert_eq!(reopened.animation_assets, p.animation_assets);
    let old = format!(
        "{PLAYER_PACKAGE_V4} {PLAYER_AUTHORING} {PLAYER_EXPOSURE_TIMING} {PLAYER_TEXTURE_CAPABILITY}"
    );
    assert!(
        check_player_features(old.as_bytes(), &p)
            .unwrap_err()
            .contains(PLAYER_EXPOSURE_EVENTS)
    );
    check_player_features(format!("{old} {PLAYER_EXPOSURE_EVENTS}").as_bytes(), &p).unwrap();
    assert!(
        check_web_player_features(&p, b"legacy", b"legacy")
            .unwrap_err()
            .contains(PLAYER_EXPOSURE_EVENTS)
    );
    p.events.remove("a");
    assert!(p.validate().unwrap_err().contains("fieldless"));
    p.events.insert(
        "a".into(),
        serde_json::from_value(serde_json::json!({
            "fields": {"amount": {"type": "number", "default": 1}}
        }))
        .unwrap(),
    );
    let entity = &mut p.scene.entities[0];
    entity.animation_set = Some(
        p.animation_assets
            .remove(&entity.animation_asset.take().unwrap())
            .unwrap()
            .set,
    );
    assert!(p.validate().unwrap_err().contains("fieldless"));
}

#[test]
fn exposure_events_use_the_new_prefab_sender_after_slot_reuse() {
    let mut p = walkers(1);
    let id = Uuid::from_u128(500);
    let mut entity = p.scene.entities.pop().unwrap();
    entity.animation_set = Some(
        p.animation_assets
            .remove(&entity.animation_asset.take().unwrap())
            .unwrap()
            .set,
    );
    p.prefabs.insert(
        id,
        crate::Prefab {
            id,
            name: "Walker".into(),
            max_instances: 1,
            entities: vec![entity],
        },
    );
    let mut rt = Runtime::new(&p).unwrap();
    let mut previous = Uuid::nil();
    for _ in 0..2 {
        let sender = rt.request_spawn(id, [0.; 2], 0., None).unwrap();
        assert_ne!(sender, previous);
        rt.step(1. / 60., Default::default());
        assert_eq!(sends(rt.events.current()), [(sender, 0), (sender, 1)]);
        assert!(rt.spawner.as_mut().unwrap().request_despawn(sender));
        rt.step(1. / 60., Default::default());
        assert!(sends(rt.events.current()).is_empty());
        previous = sender;
    }
    p.events.remove("a");
    assert!(p.validate().unwrap_err().contains("fieldless"));
}

#[test]
fn exposure_events_explicit_direction_entry_is_not_delayed_or_repeated() {
    let mut p = walkers(1);
    let state = p.animation_assets.values().next().unwrap().set.entry;
    let entity = p.scene.entities[0].id;
    p.scene.sequences.push(
        serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "name": "Restart", "trigger": {"kind":"scene_started"},
            "cues": [{"id": Uuid::new_v4(), "tick": 0, "action": {
                "kind": "animation", "entity": entity, "state": state
            }}]
        }))
        .unwrap(),
    );
    let mut rt = Runtime::new(&p).unwrap();
    rt.step(1. / 60., Default::default());
    assert_eq!(
        sends(rt.events.current()),
        [(entity, 0), (entity, 1), (entity, 0)]
    );
    rt.step(1. / 60., Default::default());
    assert_eq!(sends(rt.events.current()), [(entity, 1)]);
}

#[test]
fn local_coop_replay_drives_exposure_events_from_each_players_own_pad() {
    let mut p = walkers(0);
    p.settings.two_dimensional = true;
    p.scene = serde_json::from_str(include_str!(
        "../../../../examples/local-pad-coop/scenes/main.mirscene"
    ))
    .unwrap();
    let (&asset, animation) = p.animation_assets.iter_mut().next().unwrap();
    let mut jump = State::new("Jump".into());
    let mut key = animation.set.states[0].clip.exposures_v1[0].clone();
    p.events.insert("jumped".into(), Default::default());
    key.event = Some("jumped".into());
    jump.clip.looping = false;
    jump.clip.exposures_v1.push(key);
    animation.set.states[0].transitions.push(Transition {
        target: jump.id,
        enabled: true,
        condition: Condition::Jump,
    });
    animation.set.states.push(jump);
    for player in &mut p.scene.entities[..2] {
        player.animation_asset = Some(asset);
    }
    let mut rt = Runtime::new(&p).unwrap();
    let frames = super::exposure_trace::read_frames_checked(
        include_bytes!("../../../../examples/local-pad-coop/replay.json").as_slice(),
        |input| Ok(rt.input_frame(input)),
    )
    .unwrap();
    let mut trace = checkpoint::Trace::default();
    let mut jumps = Vec::new();
    for (tick, input) in frames.iter().enumerate() {
        trace
            .record(checkpoint::Action::Frame(rt.observed_frame(input)))
            .unwrap();
        rt.step_frame(1. / 60., input);
        for (sender, event) in sends(&rt.events.dispatch) {
            if event == p.event_index("jumped").unwrap() {
                jumps.push((tick + 1, sender));
            }
        }
    }
    assert_eq!(jumps, [(17, p.scene.entities[0].id)]);
    let game = checkpoint::game_id(&p).unwrap();
    let bytes = checkpoint::encode(&game, 1, &trace, &rt).unwrap();
    let (_, _, replay) = checkpoint::restore(&p, &game, &bytes).unwrap();
    assert_eq!(
        checkpoint::state_hash(&rt).unwrap(),
        checkpoint::state_hash(&replay).unwrap()
    );
}
