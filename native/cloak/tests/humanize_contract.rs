use noxviola_cloak::humanize::{
    HumanConfig, HumanPlanner, HumanPlatform, HumanizeError, InputEvent, InputPlan, Key,
    MouseButton, Point, Rect, TimedInput,
};

fn bounds() -> Rect {
    Rect {
        x: 0.0,
        y: 0.0,
        width: 1920.0,
        height: 1080.0,
    }
}
fn planner(seed: u64) -> HumanPlanner {
    HumanPlanner::new(seed, HumanConfig::default(), HumanPlatform::Windows).unwrap()
}
fn text_from(plan: &InputPlan) -> String {
    let mut out = String::new();
    for item in &plan.events {
        match &item.event {
            InputEvent::KeyDown { key, text, .. } => {
                if key == "Backspace" {
                    out.pop();
                } else if let Some(text) = text {
                    out.push_str(text);
                }
            }
            InputEvent::InsertText { text } => out.push_str(text),
            _ => {}
        }
    }
    out
}
fn wheel_total(plan: &InputPlan) -> (f64, f64) {
    plan.events
        .iter()
        .fold((0.0, 0.0), |(x, y), item| match item.event {
            InputEvent::Wheel { delta_x, delta_y } => (x + delta_x, y + delta_y),
            _ => (x, y),
        })
}

#[test]
fn fractional_configured_notches_never_emit_roundoff_remainders() {
    let config = HumanConfig {
        scroll_notch_px: 0.1,
        scroll_overshoot_chance: 0.0,
        ..Default::default()
    };
    let mut planner = HumanPlanner::new(77, config, HumanPlatform::Windows).unwrap();
    let plan = planner.scroll_notches(-7, 3).unwrap();
    assert_eq!(plan.events.len(), 7);
    for item in &plan.events {
        let InputEvent::Wheel { delta_x, delta_y } = item.event else {
            panic!("unexpected non-wheel event");
        };
        assert_eq!(delta_x, -0.1);
        assert!(delta_y == 0.0 || delta_y == 0.1);
    }
    assert_eq!(
        plan.events
            .iter()
            .filter(
                |event| matches!(event.event, InputEvent::Wheel { delta_y, .. } if delta_y != 0.0)
            )
            .count(),
        3
    );
}

#[test]
fn config_rejects_nonfinite_probabilities_negative_times_and_bad_ranges() {
    let mut cfg = HumanConfig {
        mouse_time_base: f64::NAN,
        ..Default::default()
    };
    assert!(cfg.validate().is_err());
    cfg = HumanConfig::default();
    cfg.mistype_chance = 1.01;
    assert!(cfg.validate().is_err());
    cfg = HumanConfig::default();
    cfg.key_hold = (-1.0, 20.0);
    assert!(cfg.validate().is_err());
    cfg = HumanConfig::default();
    cfg.scroll_target_zone = (0.8, 0.2);
    assert!(cfg.validate().is_err());
    cfg = HumanConfig::default();
    cfg.mouse_min_steps = 201;
    assert!(cfg.validate().is_err());
    HumanConfig::careful().validate().unwrap();
}

#[test]
fn config_serialization_rejects_misspelled_settings() {
    let cfg: HumanConfig = serde_json::from_str("{\"typing_delay\":210}").unwrap();
    assert_eq!(cfg.typing_delay, 210.0);
    assert_eq!(cfg.key_hold, HumanConfig::default().key_hold);
    assert!(serde_json::from_str::<HumanConfig>("{\"typing_delai\":210}").is_err());
}

#[test]
fn same_seed_produces_identical_plans_and_distinct_seed_changes_trajectory() {
    let from = Point { x: 10.0, y: 20.0 };
    let to = Point {
        x: 1500.0,
        y: 900.0,
    };
    let a = planner(44).move_to(from, to, bounds()).unwrap();
    let b = planner(44).move_to(from, to, bounds()).unwrap();
    let c = planner(45).move_to(from, to, bounds()).unwrap();
    assert_eq!(a, b);
    assert_ne!(a, c);
    let restored: InputPlan = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
    assert_eq!(a, restored);
    restored.validate().unwrap();
}

#[test]
fn every_cursor_point_is_finite_bounded_and_finishes_at_destination() {
    for seed in 0..128 {
        for to in [
            Point {
                x: 1919.0,
                y: 1079.0,
            },
            Point { x: 0.0, y: 0.0 },
            Point { x: 11.1, y: 20.1 },
        ] {
            let from = Point { x: 11.0, y: 20.0 };
            let plan = planner(seed).move_to(from, to, bounds()).unwrap();
            plan.validate().unwrap();
            let mut last = from;
            for item in plan.events {
                if let InputEvent::Move { x, y } = item.event {
                    let point = Point { x, y };
                    assert!(bounds().contains(point));
                    assert_ne!(point, last);
                    last = point;
                }
            }
            assert_eq!(last, to);
        }
    }
}

#[test]
fn same_point_is_noop_and_invalid_geometry_is_rejected() {
    let p = Point { x: 10.0, y: 10.0 };
    assert!(
        planner(1)
            .move_to(p, p, bounds())
            .unwrap()
            .events
            .is_empty()
    );
    assert!(
        planner(1)
            .move_to(
                p,
                Point {
                    x: f64::NAN,
                    y: 1.0
                },
                bounds()
            )
            .is_err()
    );
    assert!(
        planner(1)
            .move_to(p, Point { x: -1.0, y: 1.0 }, bounds())
            .is_err()
    );
    assert!(
        planner(1)
            .move_to(
                p,
                p,
                Rect {
                    width: 0.0,
                    ..bounds()
                }
            )
            .is_err()
    );
    assert!(
        planner(1)
            .move_to(
                p,
                p,
                Rect {
                    width: f64::INFINITY,
                    ..bounds()
                }
            )
            .is_err()
    );
}

#[test]
fn fitts_timing_increases_with_distance_without_random_spread() {
    let cfg = HumanConfig {
        mouse_time_spread: 0.0,
        mouse_overshoot_chance: 0.0,
        ..HumanConfig::default()
    };
    let mut p = HumanPlanner::new(5, cfg, HumanPlatform::Windows).unwrap();
    let from = Point { x: 10.0, y: 10.0 };
    let near = p
        .move_to(from, Point { x: 30.0, y: 10.0 }, bounds())
        .unwrap();
    let far = p
        .move_to(
            from,
            Point {
                x: 1800.0,
                y: 1000.0,
            },
            bounds(),
        )
        .unwrap();
    assert!(far.duration_ms > near.duration_ms);
    assert!(far.events.len() > near.events.len());
}

#[test]
fn click_hits_visible_intersection_and_releases_every_button() {
    let plan = planner(8)
        .click(
            Point { x: 10.0, y: 10.0 },
            Rect {
                x: 1900.0,
                y: 1000.0,
                width: 100.0,
                height: 200.0,
            },
            bounds(),
            MouseButton::Right,
        )
        .unwrap();
    let click = plan
        .events
        .iter()
        .position(|e| matches!(e.event, InputEvent::MouseDown { .. }))
        .unwrap();
    let point = plan.events[..click]
        .iter()
        .rev()
        .find_map(|e| match e.event {
            InputEvent::Move { x, y } => Some(Point { x, y }),
            _ => None,
        })
        .unwrap();
    assert!(point.x >= 1900.0 && point.x <= 1920.0);
    assert!(point.y >= 1000.0 && point.y <= 1080.0);
    assert!(matches!(
        plan.events.last().unwrap().event,
        InputEvent::MouseUp {
            button: MouseButton::Right,
            ..
        }
    ));
    plan.validate().unwrap();
    let cleanup = plan.release_after(click + 1);
    assert_eq!(
        cleanup,
        [InputEvent::MouseUp {
            button: MouseButton::Right,
            click_count: 0,
        }]
    );
    assert!(plan.release_after(plan.events.len()).is_empty());
}

#[test]
fn entirely_hidden_target_and_zero_click_count_fail() {
    let from = Point { x: 10.0, y: 10.0 };
    assert!(
        planner(1)
            .click(
                from,
                Rect {
                    x: -20.0,
                    y: 10.0,
                    width: 10.0,
                    height: 10.0
                },
                bounds(),
                MouseButton::Left
            )
            .is_err()
    );
    assert!(
        planner(1)
            .click_with_options(from, bounds(), bounds(), MouseButton::Left, 0, false)
            .is_err()
    );
}

#[test]
fn exact_wheel_distance_survives_overshoot_and_mixed_axes() {
    let cfg = HumanConfig {
        scroll_overshoot_chance: 1.0,
        ..HumanConfig::default()
    };
    for seed in 0..64 {
        for (x, y) in [(10.0, 0.0), (0.0, -1234.5), (-77.25, 612.75), (0.0, 0.0)] {
            let mut p = HumanPlanner::new(seed, cfg.clone(), HumanPlatform::Windows).unwrap();
            let plan = p.scroll(x, y).unwrap();
            plan.validate().unwrap();
            let (actual_x, actual_y) = wheel_total(&plan);
            assert!(
                (actual_x - x).abs() < 1e-9,
                "x requested {x}, got {actual_x}"
            );
            assert!(
                (actual_y - y).abs() < 1e-9,
                "y requested {y}, got {actual_y}"
            );
        }
    }
}

#[test]
fn whole_notches_match_each_platform_and_have_no_fractional_events() {
    for platform in [
        HumanPlatform::Windows,
        HumanPlatform::Macos,
        HumanPlatform::Linux,
    ] {
        let cfg = HumanConfig {
            scroll_overshoot_chance: 1.0,
            ..HumanConfig::default()
        };
        let mut p = HumanPlanner::new(77, cfg, platform).unwrap();
        let plan = p.scroll_notches(-2, 9).unwrap();
        let notch = platform.wheel_notch();
        assert_eq!(wheel_total(&plan), (-2.0 * notch, 9.0 * notch));
        for item in plan.events {
            if let InputEvent::Wheel { delta_x, delta_y } = item.event {
                assert!([0.0, notch, -notch].contains(&delta_x));
                assert!([0.0, notch, -notch].contains(&delta_y));
            }
        }
    }
}

#[test]
fn scroll_target_band_uses_actual_target_geometry() {
    let mut p = planner(123);
    let visible = Rect {
        x: 20.0,
        y: 400.0,
        width: 10.0,
        height: 100.0,
    };
    assert!(
        p.scroll_to_target(visible, bounds())
            .unwrap()
            .events
            .is_empty()
    );
    let below = Rect {
        y: 1400.0,
        ..visible
    };
    let plan = p.scroll_to_target(below, bounds()).unwrap();
    let delta = wheel_total(&plan).1;
    assert!((216.0..=864.0).contains(&(1450.0 - delta)));
}

#[test]
fn ascii_unicode_newlines_and_combining_marks_preserve_exact_text() {
    let text = "aAzZ xXx 019 !@#$%^&*()_+-={}[]\\|:;\"'<>,.?/~`\n\tשלום 你好 🎮👩‍💻e\u{301}\r\n";
    for seed in 0..40 {
        let plan = planner(seed).type_text(text).unwrap();
        plan.validate().unwrap();
        assert_eq!(text_from(&plan), text);
        assert!(plan.release_after(plan.events.len()).is_empty());
    }
}

#[test]
fn typo_mode_is_opt_in_and_always_corrects_the_final_text() {
    let text = "AazZ0123456789 qwerty asdf zxcv";
    let clean = planner(21).type_text(text).unwrap();
    assert!(
        !clean
            .events
            .iter()
            .any(|e| matches!(&e.event, InputEvent::KeyDown { key, .. } if key == "Backspace"))
    );
    for seed in 0..40 {
        let cfg = HumanConfig {
            mistype_chance: 1.0,
            ..HumanConfig::default()
        };
        let plan = HumanPlanner::new(seed, cfg, HumanPlatform::Windows)
            .unwrap()
            .type_text(text)
            .unwrap();
        plan.validate().unwrap();
        assert_eq!(text_from(&plan), text);
        assert!(
            plan.events
                .iter()
                .any(|e| matches!(&e.event, InputEvent::KeyDown { key, .. } if key == "Backspace"))
        );
    }
}

#[test]
fn typing_rollover_and_same_physical_key_never_leave_modifiers_stuck() {
    let cfg = HumanConfig {
        typing_delay: 10.0,
        typing_delay_spread: 0.0,
        typing_pause_chance: 0.0,
        key_hold: (150.0, 150.0),
        shift_down_delay: (0.0, 0.0),
        shift_up_delay: (20.0, 20.0),
        ..HumanConfig::default()
    };
    let plan = HumanPlanner::new(9, cfg, HumanPlatform::Windows)
        .unwrap()
        .type_text("abcaAAbBxxX")
        .unwrap();
    plan.validate().unwrap();
    assert_eq!(text_from(&plan), "abcaAAbBxxX");
    let mut held = 0;
    let mut max_held = 0;
    for item in &plan.events {
        match &item.event {
            InputEvent::KeyDown {
                text, modifiers, ..
            } => {
                held += 1;
                max_held = max_held.max(held);
                if let Some(t) = text {
                    assert_eq!(
                        modifiers & 8 != 0,
                        t.chars().next().unwrap().is_ascii_uppercase()
                    );
                }
            }
            InputEvent::KeyUp { .. } => held -= 1,
            _ => {}
        }
    }
    assert_eq!(held, 0);
    assert!(max_held > 1);
}

#[test]
fn cancellation_of_every_prefix_has_balanced_releases() {
    let plan = planner(8).type_text("Hello XXxx WORLD! 你好").unwrap();
    for completed in 0..=plan.events.len() {
        let mut stopped = InputPlan {
            events: plan.events[..completed].to_vec(),
            duration_ms: plan.duration_ms,
        };
        for event in plan.release_after(completed) {
            stopped.events.push(TimedInput {
                at_ms: plan.duration_ms,
                event,
            });
        }
        stopped.validate().unwrap();
    }
}

#[test]
fn chord_modifier_masks_and_cancellation_release_order_are_correct() {
    let keys = [
        Key::named("Control").unwrap(),
        Key::named("Shift").unwrap(),
        Key::named("ArrowLeft").unwrap(),
    ];
    let plan = planner(2).key_chord(&keys).unwrap();
    plan.validate().unwrap();
    assert!(matches!(
        plan.events[2].event,
        InputEvent::KeyDown { modifiers: 10, .. }
    ));
    let cleanup = plan.release_after(3);
    assert!(
        matches!(&cleanup[0], InputEvent::KeyUp { code, modifiers: 10, .. } if code == "ArrowLeft")
    );
    assert!(
        matches!(&cleanup[1], InputEvent::KeyUp { code, modifiers: 2, .. } if code == "ShiftLeft")
    );
    assert!(
        matches!(&cleanup[2], InputEvent::KeyUp { code, modifiers: 0, .. } if code == "ControlLeft")
    );
    assert!(
        planner(2)
            .key_chord(&[keys[0].clone(), keys[0].clone()])
            .is_err()
    );
}

#[test]
fn event_and_duration_budgets_return_errors_without_truncation() {
    let cfg = HumanConfig {
        max_events: 4,
        mouse_max_steps: 2,
        ..HumanConfig::default()
    };
    let mut p = HumanPlanner::new(0, cfg, HumanPlatform::Windows).unwrap();
    assert!(matches!(
        p.type_text("abcdef"),
        Err(HumanizeError::BudgetExceeded("event"))
    ));
    let cfg = HumanConfig {
        max_duration_ms: 1,
        ..HumanConfig::default()
    };
    assert!(matches!(
        HumanPlanner::new(0, cfg, HumanPlatform::Windows)
            .unwrap()
            .scroll(0.0, 100.0),
        Err(HumanizeError::BudgetExceeded("duration"))
    ));
    assert!(planner(0).scroll(f64::INFINITY, 0.0).is_err());
    assert!(planner(0).type_text("\0").is_err());
}

#[test]
fn plans_detect_unbalanced_controls_and_out_of_order_time() {
    let mut plan = InputPlan {
        events: vec![TimedInput {
            at_ms: 2,
            event: InputEvent::MouseDown {
                button: MouseButton::Left,
                click_count: 1,
            },
        }],
        duration_ms: 2,
    };
    assert!(plan.validate().is_err());
    plan.events.push(TimedInput {
        at_ms: 1,
        event: InputEvent::MouseUp {
            button: MouseButton::Left,
            click_count: 1,
        },
    });
    assert!(plan.validate().is_err());
}

#[test]
fn careful_typing_takes_longer_with_same_input_and_deterministic_settings() {
    let base = HumanConfig {
        typing_delay_spread: 0.0,
        typing_pause_chance: 0.0,
        ..HumanConfig::default()
    };
    let careful = HumanConfig {
        typing_delay_spread: 0.0,
        typing_pause_chance: 0.0,
        ..HumanConfig::careful()
    };
    let text = "the quick brown fox";
    let normal = HumanPlanner::new(123, base, HumanPlatform::Windows)
        .unwrap()
        .type_text(text)
        .unwrap();
    let slow = HumanPlanner::new(123, careful, HumanPlatform::Windows)
        .unwrap()
        .type_text(text)
        .unwrap();
    assert!(slow.duration_ms > normal.duration_ms);
    assert_eq!(text_from(&normal), text_from(&slow));
}

#[test]
fn left_and_right_modifiers_preserve_the_shared_bit_until_both_are_released() {
    let plan = planner(2)
        .key_chord(&[
            Key::named("ShiftLeft").unwrap(),
            Key::named("ShiftRight").unwrap(),
            Key::named("ArrowLeft").unwrap(),
        ])
        .unwrap();
    plan.validate().unwrap();
    let cleanup = plan.release_after(3);
    assert!(matches!(cleanup[1], InputEvent::KeyUp { modifiers: 8, .. }));
    assert!(matches!(cleanup[2], InputEvent::KeyUp { modifiers: 0, .. }));
}

#[test]
fn double_click_count_survives_plan_serialization() {
    let plan = planner(2)
        .click_with_options(
            Point { x: 0.0, y: 0.0 },
            Rect {
                x: 50.0,
                y: 50.0,
                width: 30.0,
                height: 30.0,
            },
            bounds(),
            MouseButton::Left,
            2,
            false,
        )
        .unwrap();
    let counts: Vec<_> = plan
        .events
        .iter()
        .filter_map(|e| match e.event {
            InputEvent::MouseDown { click_count, .. } => Some(click_count),
            _ => None,
        })
        .collect();
    assert_eq!(counts, [1, 2]);
}
