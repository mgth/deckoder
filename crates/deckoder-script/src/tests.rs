use super::*;

fn binding(script: &str) -> Binding {
    Binding {
        layer: "Main".into(),
        pos: Pos::new(0, 0),
        script: script.into(),
        params: BTreeMap::new(),
    }
}

fn host_with(source: &str) -> ScriptHost {
    let mut h = ScriptHost::new();
    let src = source.to_owned();
    h.sync(&[binding("s")], &move |_| Ok(src.clone()), &[]);
    h
}

fn text(h: &ScriptHost) -> Option<String> {
    h.overlay("Main", Pos::new(0, 0))?.text.clone()
}

const COUNTER: &str = r#"
return {
    init = function(key) key.state.n = key.params.from or 0 end,
    tick = function(key) key.text = tostring(key.state.n) end,
    press = function(key) key.state.n += 1 end,
}
"#;

#[test]
fn init_then_tick_draw_the_key() {
    let mut h = host_with(COUNTER);
    assert!(h.tick(Instant::now(), &[]));
    assert_eq!(text(&h).as_deref(), Some("0"));
    assert_eq!(h.next_deadline(), None, "no `every`: no more ticks");
}

#[test]
fn press_updates_state_and_ticks_again() {
    let mut h = host_with(COUNTER);
    h.tick(Instant::now(), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    assert_eq!(text(&h).as_deref(), Some("0"), "drawn by the next tick");
    assert!(h.next_deadline().is_some());
    assert!(h.tick(Instant::now(), &[]));
    assert_eq!(text(&h).as_deref(), Some("2"));
    assert_eq!(h.next_deadline(), None);
    h.tick_all_soon(Instant::now());
    assert!(h.next_deadline().is_some());
}

#[test]
fn params_reach_the_script() {
    let mut h = ScriptHost::new();
    let mut b = binding("s");
    b.params.insert("from".into(), toml::Value::Integer(41));
    h.sync(&[b], &|_| Ok(COUNTER.into()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("41"));
}

#[test]
fn editing_the_script_keeps_the_state() {
    let mut h = host_with(COUNTER);
    h.press("Main", Pos::new(0, 0), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    let edited = COUNTER.replace("tostring(key.state.n)", r##""#" .. key.state.n"##);
    h.sync(&[binding("s")], &move |_| Ok(edited.clone()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("#2"));
}

#[test]
fn every_schedules_ticks() {
    let mut h = host_with(
        r#"return { every = 0.5, tick = function(key, dt) key.state.n = (key.state.n or 0) + 1; key.text = tostring(key.state.n) end }"#,
    );
    let t0 = Instant::now();
    h.tick(t0, &[]);
    let next = h.next_deadline().unwrap();
    assert!(next >= t0 + Duration::from_millis(450), "{:?}", next - t0);
    assert!(!h.tick(t0 + Duration::from_millis(100), &[]), "not due yet");
    assert!(h.tick(next, &[]));
    assert_eq!(text(&h).as_deref(), Some("2"));
}

#[test]
fn deck_api_queues_actions_and_sees_layers() {
    let mut h = host_with(
        r#"return { press = function(key)
            if deck.visible("Dev") then deck.hide("Dev") else deck.show("Dev") end
            deck.launch("kate", {"a.txt"})
            deck.open("https://example.org")
            deck.back_to("Main")
        end }"#,
    );
    h.press("Main", Pos::new(0, 0), &["Main".into(), "Dev".into()]);
    let effects = h.take_effects();
    assert_eq!(
        effects[0],
        Action::Layer {
            op: LayerOp::Hide,
            layer: "Dev".into()
        }
    );
    assert!(
        matches!(&effects[1], Action::Launch { program, args, .. } if program == "kate" && args == &["a.txt"])
    );
    assert!(matches!(&effects[2], Action::Open { target } if target == "https://example.org"));
    assert!(matches!(&effects[3], Action::UnstackTo { layer, included: false } if layer == "Main"));
    assert!(h.take_effects().is_empty());
}

#[test]
fn errors_are_reported_with_the_line() {
    let h = host_with("return {\n  tick = function(key) key.text = 'a' .. nil end,\n");
    let errors = h.errors();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].key.is_none());
    assert!(
        errors[0].message.contains("scripts/s.luau:3"),
        "{}",
        errors[0].message
    );

    let mut h = host_with("return {\n  tick = function(key)\n    key.text = 'a' .. nil\n  end,\n}");
    h.tick(Instant::now(), &[]);
    let e = h.error("Main", Pos::new(0, 0)).unwrap();
    assert!(e.contains("scripts/s.luau:3"), "{e}");

    let mut h = host_with("return { tick = function(key) key.background = 'vert' end }");
    h.tick(Instant::now(), &[]);
    assert!(
        h.error("Main", Pos::new(0, 0))
            .unwrap()
            .contains("key.background")
    );

    let h = host_with("local x = 1");
    assert!(h.errors()[0].message.contains("return"), "{:?}", h.errors());
}

#[test]
fn an_error_stays_until_its_function_succeeds() {
    let mut h = host_with(
        "return { tick = function(key) key.text = key.state.ok and 'ok' or nil .. 'x' end, press = function(key) key.state.ok = true end }",
    );
    h.tick(Instant::now(), &[]);
    let e = h.error("Main", Pos::new(0, 0)).unwrap().to_owned();
    assert!(!e.contains("traceback"), "{e}");
    // `press` succeeds but does not fix `tick`: the error stays until tick runs.
    h.press("Main", Pos::new(0, 0), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), Some(e.as_str()));
    h.tick(Instant::now(), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), None);
}

#[test]
fn endless_loops_are_interrupted() {
    let mut h = host_with("return { press = function(key) while true do end end }");
    let t = Instant::now();
    h.press("Main", Pos::new(0, 0), &[]);
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(
        h.error("Main", Pos::new(0, 0))
            .unwrap()
            .contains("interrompu")
    );
    // The VM still works afterwards.
    h.sync(
        &[binding("s")],
        &|_| Ok("return { tick = function(key) key.text = 'ok' end }".into()),
        &[],
    );
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("ok"));
}

#[test]
fn scripts_cannot_touch_globals_or_each_other() {
    let mut h = ScriptHost::new();
    let a = binding("a");
    let mut b = binding("b");
    b.pos = Pos::new(0, 1);
    h.sync(
        &[a, b],
        &|name| {
            Ok(match name {
                "a" => "shared = 'a'; return { tick = function(key) key.text = tostring(shared) end }",
                _ => "return { tick = function(key) key.text = tostring(shared); deck.show = nil end }",
            }
            .into())
        },
        &[],
    );
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("a"));
    assert_eq!(
        h.overlay("Main", Pos::new(0, 1))
            .and_then(|o| o.text.clone())
            .as_deref(),
        Some("nil"),
        "b does not see a's globals"
    );
    assert!(
        h.error("Main", Pos::new(0, 1))
            .unwrap()
            .contains("readonly")
    );
}

#[test]
fn print_goes_to_the_log() {
    let mut h = host_with("return { tick = function(key) print('bonjour', 42) end }");
    h.tick(Instant::now(), &[]);
    assert_eq!(h.log(), ["[s] bonjour\t42"]);
}

#[test]
fn missing_script_is_an_error_and_removed_keys_go_away() {
    let mut h = ScriptHost::new();
    h.sync(
        &[binding("x")],
        &|_| Err("scripts/x.luau introuvable".into()),
        &[],
    );
    assert_eq!(
        h.error("Main", Pos::new(0, 0)),
        Some("scripts/x.luau introuvable")
    );
    h.sync(&[], &|_| unreachable!(), &[]);
    assert!(h.errors().is_empty());
    assert!(h.overlay("Main", Pos::new(0, 0)).is_none());
}

#[test]
fn desktop_api_queues_actions_and_reads_state() {
    let mut h = host_with(
        r#"return { press = function(key)
            deck.keys("ctrl+c")
            deck.type("Bonjour")
            deck.set_volume("+5%")
            deck.set_volume("toggle_mute", "input")
            local w = deck.window()
            local v, muted = deck.volume()
            key.text = w.class .. " " .. v .. " " .. tostring(muted)
        end }"#,
    );
    h.set_window(Some(WindowInfo {
        class: "kate".into(),
        ..Default::default()
    }));
    h.set_volume_query(Box::new(|d| {
        (d == AudioDevice::Output).then_some((0.5, false))
    }));
    h.press("Main", Pos::new(0, 0), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), None);
    assert_eq!(text(&h).as_deref(), Some("kate 0.5 false"));
    let e = h.take_effects();
    assert_eq!(
        e[0],
        Action::Keys {
            keys: "ctrl+c".into()
        }
    );
    assert_eq!(
        e[1],
        Action::Type {
            text: "Bonjour".into()
        }
    );
    assert_eq!(
        e[3],
        Action::Volume {
            device: AudioDevice::Input,
            change: VolumeChange::ToggleMute
        }
    );

    let mut h = host_with(r#"return { press = function(key) deck.set_volume("fort") end }"#);
    h.press("Main", Pos::new(0, 0), &[]);
    assert!(h.error("Main", Pos::new(0, 0)).unwrap().contains("fort"));
}

const SITE: &str = r#"
return {
    button = {
        label = "Site web",
        params = {
            { name = "url", kind = "text", label = "Adresse" },
            { name = "titre", kind = "text?" },
            { name = "taille", kind = "number", default = 0.3 },
        },
    },
    tick = function(key)
        key.text = (key.params.titre or key.params.url or "?") .. " " .. key.params.taille
    end,
    press = function(key) deck.open(key.params.url) end,
}
"#;

#[test]
fn button_types_fill_defaults_and_require_params() {
    let mut h = ScriptHost::new();
    let mut b = binding("site");
    let src = SITE.to_owned();
    let read = move |_: &str| Ok(src.clone());
    h.sync(&[b.clone()], &read, &[]);
    h.tick(Instant::now(), &[]);
    let t = h.button_type("site").unwrap();
    assert_eq!(t.label, "Site web");
    assert_eq!(t.params.len(), 3);
    assert!(t.params[0].required() && !t.params[1].required() && !t.params[2].required());
    assert_eq!(t.params[1].kind, ParamKind::Text);
    assert!(
        h.error("Main", Pos::new(0, 0))
            .unwrap()
            .contains("« url » manquant"),
        "{:?}",
        h.error("Main", Pos::new(0, 0))
    );
    b.params
        .insert("url".into(), toml::Value::String("https://kde.org".into()));
    h.sync(&[b], &read, &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), None);
    assert_eq!(text(&h).as_deref(), Some("https://kde.org 0.3"));
}

#[test]
fn describe_reads_the_type_and_its_mistakes() {
    let t = describe("site", SITE).unwrap().unwrap();
    assert_eq!(t.params[2].default, Some(toml::Value::Float(0.3)));
    assert_eq!(describe("c", COUNTER).unwrap(), None);
    let bad = r#"return { button = { params = { { name = "x", kind = "texte" } } } }"#;
    let e = describe("b", bad).unwrap_err();
    assert!(e.contains("texte") && e.contains("scripts/b.luau"), "{e}");
}
