//! Frozen pre-compaction implementation (b11ebf5), used only for equivalence and timing.
use super::*;

impl Time {
    fn expire_reference(&mut self, events: &mut events::TickEvents) {
        let mut index = 0;
        while index < self.timers.len() {
            let timer = self.timers[index];
            let now = self.now(timer.clock);
            let definition = self.defs[usize::from(timer.def)];
            let mut due = timer.due;
            let mut crossings = 0;
            let mut ended = false;
            while due <= now && crossings < MAX_CROSSINGS {
                crossings += 1;
                let target = Some(timer.target).filter(|id| !id.is_nil());
                events.user.mark();
                if events
                    .user
                    .begin(&events.user_schema, definition.event, target)
                    .is_ok()
                {
                    let _ = events.user.send(Uuid::nil());
                }
                if timer.period == 0 {
                    ended = true;
                    break;
                }
                due += timer.period;
            }
            if ended {
                self.timers.remove(index);
            } else {
                self.timers[index].due = due;
                index += 1;
            }
        }
    }
}

impl Runtime {
    fn step_tweens_reference(&mut self) {
        for index in 0..self.time.requests.len() {
            let TweenRequest { spec, stop, .. } = self.time.requests[index];
            if stop {
                self.stop_tween(&spec.target);
            } else {
                self.start_tween(spec);
            }
        }
        self.time.requests.clear();
        let mut index = 0;
        while index < self.time.tweens.len() {
            let tween = self.time.tweens[index];
            let spec = tween.spec;
            let span = u64::from(spec.ticks) * 1000;
            let elapsed = self
                .time
                .now(spec.effective_clock())
                .saturating_sub(tween.start);
            let done = elapsed >= span;
            let mut value = spec.to.map(f64::from);
            if !done {
                let eased = spec.easing.apply(elapsed as f64 / span as f64);
                let mut to = value;
                // Blend quaternions along the shorter arc.
                if tween.count == 4
                    && matches!(spec.target, TweenTarget::Rotation { .. })
                    && (0..4)
                        .map(|i| f64::from(tween.from[i]) * to[i])
                        .sum::<f64>()
                        < 0.
                {
                    to = to.map(|v| -v);
                }
                for (i, slot) in value.iter_mut().enumerate() {
                    let from = f64::from(tween.from[i]);
                    *slot = from + (to[i] - from) * eased;
                }
            }
            let alive = self.write_tween(&tween, value);
            if done || !alive {
                self.time.tweens.remove(index);
            } else {
                index += 1;
            }
        }
        self.report_time_overflow();
    }
}

#[derive(Clone, Copy, Debug)]
enum Load {
    Live,
    Alternating,
    All,
}

fn scene(n: usize) -> (Project, Vec<Uuid>) {
    let mut p = project();
    p.settings.time.timers = 1024;
    p.settings.time.tweens = 1024;
    // An authored cue enables the runtime's preallocated tween pool. We drive
    // only the time systems below, so this cue itself is never dispatched.
    p.scene.sequences.push(rule(
        Trigger::SceneStarted,
        Clock::Real,
        vec![(
            0,
            tween(TweenTarget::TimeScale, [1., 0., 0., 0.], 1, Clock::Real),
        )],
    ));
    p.timers = vec![
        timer("game", 1, false, Clock::Game, "done"),
        timer("real", 1, false, Clock::Real, "real_done"),
        timer("repeat", 1, true, Clock::Game, "done"),
    ];
    let ids = (0..n).map(|i| sprite(&mut p, &format!("A{i}"))).collect();
    (p, ids)
}

fn prepare(w: &mut Runtime, ids: &[Uuid], load: Load, scale: u16) {
    for (i, &entity) in ids.iter().enumerate() {
        let real = i % 4 >= 2;
        let expires = match load {
            Load::Live => false,
            Load::Alternating => i % 2 == 0,
            Load::All => true,
        };
        let ticks = if expires { 1 } else { 10 };
        assert!(w.time.start_timer(u16::from(real), entity, ticks));
        assert!(w.start_tween(TweenSpec {
            target: TweenTarget::Position { entity },
            from: Some([0.; 4]),
            to: [i as f32 + 1.; 4],
            easing: Easing::SmoothStep,
            ticks,
            clock: if real { Clock::Real } else { Clock::Game },
        }));
    }
    w.time.set_scale(scale);
    w.time.advance(false);
}

fn run(w: &mut Runtime, reference: bool) {
    if reference {
        w.time.expire_reference(&mut w.events);
        w.step_tweens_reference();
    } else {
        w.expire_timers();
        w.step_tweens();
    }
}

#[test]
fn simultaneous_expiry_matches_ordered_removal() {
    for n in [0, 1, 32, 256, 1024] {
        let (p, ids) = scene(n);
        for load in [Load::Live, Load::Alternating, Load::All] {
            for scale in [0, 1000, 4000] {
                let mut a = Runtime::new(&p).unwrap();
                let mut b = Runtime::new(&p).unwrap();
                for w in [&mut a, &mut b] {
                    prepare(w, &ids, load, scale);
                }
                for tick in 0..2 {
                    let old = allocation_counter::measure(|| run(&mut a, true));
                    let new = allocation_counter::measure(|| run(&mut b, false));
                    assert_eq!((old.count_total, new.count_total), (0, 0));
                    for w in [&mut a, &mut b] {
                        w.events.publish_user();
                    }
                    assert_eq!(a.events.current(), b.events.current());
                    assert_eq!(
                        a.events.dropped_user_events(),
                        b.events.dropped_user_events()
                    );
                    for &id in &ids {
                        assert_eq!(x(&a, id), x(&b, id));
                    }
                    assert_eq!(
                        state_hash(&a).unwrap(),
                        state_hash(&b).unwrap(),
                        "{n} {load:?} {scale} {tick}"
                    );
                    if tick == 0 {
                        for w in [&mut a, &mut b] {
                            w.events.begin(&Default::default());
                            if n > 0 {
                                // A stale handle between evaluation and the next write.
                                if let Some(tween) = w.time.tweens.first_mut() {
                                    tween.handle = None;
                                }
                                if w.time.timers.len() < 1024 {
                                    assert!(w.time.start_timer(2, ids[0], 1));
                                }
                            }
                            w.time.advance(false);
                        }
                        assert_eq!(a.events.dispatch, b.events.dispatch);
                    }
                }
            }
        }
    }
}

#[test]
#[ignore = "run separately for timings with --nocapture"]
fn measure_expiry() {
    for n in [0, 1, 32, 256, 1024] {
        let (p, ids) = scene(n);
        for load in [Load::Live, Load::Alternating, Load::All] {
            let mut w = Runtime::new(&p).unwrap();
            prepare(&mut w, &ids, load, 1000);
            let timers = w.time.timers.clone();
            let tweens = w.time.tweens.clone();
            let mut samples = [Vec::new(), Vec::new()];
            for i in 0..220 {
                for j in [i % 2, 1 - i % 2] {
                    w.events.reset();
                    w.time.timers.clone_from(&timers);
                    w.time.tweens.clone_from(&tweens);
                    let start = std::time::Instant::now();
                    run(std::hint::black_box(&mut w), j == 0);
                    let ns = start.elapsed().as_nanos();
                    if i >= 20 {
                        samples[j].push(ns);
                    }
                }
            }
            let times = samples.map(|mut v| {
                v.sort_unstable();
                (v[99], v[189])
            });
            println!("{n} {load:?} ns {times:?}");
        }
    }
}
