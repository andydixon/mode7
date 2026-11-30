//! Timed story runner with pressure and subtle corrupted echoes. Port of js/story/story.js;
//! see that file's header for the step types.

use crate::teletext::*;
use serde_json::Value;
use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

const END: &str = "__END__";

struct State {
    vars: HashMap<String, Value>,
    start: Instant,
    steps_seen: u64,
    echo_cooldown: u32,
    echo_history: Vec<String>,
}

pub fn run(t: &mut Term, story: &Value) -> Result<(), String> {
    let mut st = State { vars: HashMap::new(), start: Instant::now(), steps_seen: 0, echo_cooldown: 0, echo_history: Vec::new() };
    t.set_pressure(0.0);

    let mut scene_id = story["startScene"].as_str().unwrap_or("").to_string();
    while !scene_id.is_empty() {
        let steps = story["scenes"][&scene_id]["steps"].as_array().ok_or(format!("Unknown scene: {scene_id}"))?;
        let mut next = None;
        for step in steps {
            let Some(ty) = step["type"].as_str() else { continue };
            update_pressure_baseline(t, &mut st, ty);
            next = execute_step(t, story, &mut st, step, ty)?;
            maybe_print_echo(t, &mut st);
            if next.is_some() {
                break;
            }
        }
        match next {
            Some(id) if id == END => break,
            Some(id) => scene_id = id,
            None => break, // scene ran out without a goto: same as the JS safety stop
        }
    }
    Ok(())
}

fn num(step: &Value, key: &str, default: u64) -> u64 {
    step[key].as_u64().unwrap_or(default)
}

fn text<'a>(step: &'a Value, key: &str) -> &'a str {
    step[key].as_str().unwrap_or("")
}

fn execute_step(t: &mut Term, story: &Value, st: &mut State, step: &Value, ty: &str) -> Result<Option<String>, String> {
    let meta = &story["meta"];
    match ty {
        "goto" => return Ok(Some(text(step, "scene").to_string())),
        "end" => return Ok(Some(END.to_string())),
        "clear" => t.clear(),
        "clearScreen" => t.clear_screen(),
        "setArea" => t.set_area(Area {
            x: num(step, "x", 1) as usize,
            y: num(step, "y", 4) as usize,
            w: num(step, "w", 38) as usize,
            h: num(step, "h", 16) as usize,
        }),
        "tighten" => {
            t.tighten(num(step, "step", 0) as usize);
            spike(t, 0.04);
        }
        "raw" => t.print_at(num(step, "x", 0) as usize, num(step, "y", 0) as usize, &render(&st.vars, text(step, "text"))),
        "line" => t.line(&render(&st.vars, text(step, "text"))),
        "lineIf" => {
            if st.vars.get(text(step, "condVar")) == Some(&step["equals"]) {
                t.line(&render(&st.vars, text(step, "text")));
            }
        }
        "beep" => t.beep(), // shortcut: terminal bell ignores freq/ms/gain
        "pause" => {
            let ms = num(step, "ms", num(meta, "defaultPauseMs", 1200));
            spike(t, (ms as f64 / 1000.0 * 0.0022).min(0.02));
            t.wait_enter_or_timeout(ms);
        }
        "pressReturn" => {
            let prompt = step["prompt"].as_str().or(meta["defaultPressPrompt"].as_str()).unwrap_or("");
            if !prompt.is_empty() {
                t.line(&render(&st.vars, prompt));
            }
            t.wait_enter_or_timeout(num(step, "timeoutMs", num(meta, "defaultPressTimeoutMs", 1600)));
        }
        "return" => match step["timeoutMs"].as_u64() {
            Some(ms) => {
                t.wait_enter_or_timeout(ms);
            }
            None => t.wait_enter(),
        },
        "input" => {
            let mut val = t.read_text(num(step, "maxLen", 18) as usize);
            if step["trim"].as_bool() == Some(true) {
                val = val.trim().to_string();
            }
            if step["upper"].as_bool() == Some(true) {
                val = val.to_uppercase();
            }
            if val.is_empty() {
                let from_meta = step["defaultFromMeta"].as_str().map(|k| &meta[k]);
                val = step["default"].as_str().or(from_meta.and_then(Value::as_str)).unwrap_or("").to_string();
            }
            st.vars.insert(text(step, "var").to_string(), Value::from(val));
            spike(t, 0.02);
        }
        "yesno" => {
            let y = t.yes_no();
            st.vars.insert(text(step, "var").to_string(), Value::from(y as u64));
            spike(t, 0.015);
        }
        "branch" => {
            let var = text(step, "var");
            let v = st.vars.get(var).map(value_str).unwrap_or_default();
            let target = step["cases"][&v].as_str().ok_or(format!("Branch missing case for {var}={v}"))?;
            return Ok(Some(target.to_string()));
        }
        "glitch" => {
            spike(t, 0.03);
            glitch_burst(t, story, num(step, "rounds", 10).max(1), num(step, "intensity", 3).max(1));
        }
        _ => {}
    }
    Ok(None)
}

fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn tag_code(tag: &str) -> Option<char> {
    Some(match tag {
        "BLACK" => CC_BLACK,
        "RED" => CC_RED,
        "GREEN" => CC_GREEN,
        "YELLOW" => CC_YELLOW,
        "BLUE" => CC_BLUE,
        "MAGENTA" => CC_MAGENTA,
        "CYAN" => CC_CYAN,
        "WHITE" => CC_WHITE,
        "FLASH" => CC_FLASH,
        "STEADY" => CC_STEADY,
        _ => return None,
    })
}

/// Substitute {{var}} and turn [COLOUR] tags into control codes.
/// Unlike the JS, tags typed by the player inside a {{var}} stay literal text.
fn render(vars: &HashMap<String, Value>, src: &str) -> String {
    let mut out = String::new();
    let mut rest = src;
    while let Some(i) = rest.find(['{', '[']) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        if let Some(r) = rest.strip_prefix("{{") {
            if let Some(j) = r.find("}}") {
                let k = &r[..j];
                if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    out.push_str(&vars.get(k).map(value_str).unwrap_or_default());
                    rest = &r[j + 2..];
                    continue;
                }
            }
        } else if let Some(j) = rest.find(']') {
            if let Some(code) = tag_code(&rest[1..j]) {
                out.push(code);
                rest = &rest[j + 1..];
                continue;
            }
        }
        out.push_str(&rest[..1]); // '{' or '[' is one byte
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

fn pool(story: &Value, name: &str) -> Vec<String> {
    story["glitchPools"][name].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn glitch_burst(t: &mut Term, story: &Value, rounds: u64, intensity: u64) {
    let (tech, cosmic, rogue) = (pool(story, "tech"), pool(story, "cosmic"), pool(story, "rogue"));
    let rate = (0.03 + intensity as f64 * 0.02).min(0.22);
    for i in 0..rounds {
        let base = if i % 3 == 0 {
            format!("SYSTEM: {} — {}.", t.rng.pick(&tech), t.rng.pick(&cosmic))
        } else {
            t.rng.pick(&rogue).to_string()
        };
        let line: String = base.chars().map(|c| if t.rng.f() < rate { corrupt_char(c, &mut t.rng) } else { c }).collect();
        t.line(&format!("{CC_MAGENTA}{line}"));
        thread::sleep(Duration::from_millis(28 + t.rng.below(55) as u64));
    }
}

fn smoothstep(e0: f64, e1: f64, x: f64) -> f64 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn spike(t: &mut Term, amt: f64) {
    t.set_pressure(t.pressure() + amt);
}

fn update_pressure_baseline(t: &mut Term, st: &mut State, ty: &str) {
    st.steps_seen += 1;
    let step_ramp = (st.steps_seen as f64 * 0.00035).min(0.18);
    let time_ramp = (st.start.elapsed().as_secs_f64() * 0.0006).min(0.35);
    t.set_pressure(t.pressure().max(0.08 + step_ramp + time_ramp));
    match ty {
        "tighten" => spike(t, 0.015),
        "glitch" => spike(t, 0.01),
        _ => {}
    }
}

/// Occasionally repeat something the player typed, slightly damaged.
fn maybe_print_echo(t: &mut Term, st: &mut State) {
    if st.echo_cooldown > 0 {
        st.echo_cooldown -= 1;
        return;
    }
    let options: Vec<String> = ["day", "avoid", "fear", "want", "describe"]
        .iter()
        .filter_map(|k| st.vars.get(*k).map(value_str).filter(|s| !s.is_empty()).map(|s| if *k == "day" { format!("\"{s}\"") } else { s }))
        .collect();
    if options.is_empty() {
        return;
    }
    let p = t.pressure();
    let chance = 0.003 + (0.06 - 0.003) * smoothstep(0.25, 0.95, p);
    if t.rng.f() > chance {
        return;
    }

    let raw = t.rng.pick(&options).to_string();
    let rate = 0.003 + 0.02 * smoothstep(0.35, 0.95, p);
    let mut damaged: String = raw.chars().map(|c| if t.rng.f() < rate { corrupt_char(c, &mut t.rng) } else { c }).collect();
    if p > 0.78 && t.rng.f() < 0.10 && damaged.ends_with(['"', '\'', ')', ']']) {
        damaged.pop(); // rare "missing close"
    }
    let prefix = if p < 0.6 { "[MAGENTA]…[WHITE] " } else { "[CYAN]TRACE:[WHITE] " };
    let echo = render(&HashMap::new(), prefix) + &damaged;

    if st.echo_history.iter().rev().take(6).any(|e| *e == echo) {
        return;
    }
    st.echo_history.push(echo.clone());
    st.echo_cooldown = 4 + t.rng.below(8) as u32;
    t.line(&echo);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_substitutes_vars_and_tags() {
        let mut vars = HashMap::new();
        vars.insert("name".to_string(), Value::from("[RED]Ann"));
        vars.insert("ok".to_string(), Value::from(1u64));
        let out = render(&vars, "[CYAN]Hi {{name}} {{ok}} {{missing}}[NOPE] [x");
        assert_eq!(out, format!("{CC_CYAN}Hi [RED]Ann 1 [NOPE] [x"));
    }

    #[test]
    fn bundled_story_has_every_goto_and_branch_target() {
        let story: Value = serde_json::from_str(crate::STORY_JSON).unwrap();
        let scenes = story["scenes"].as_object().unwrap();
        assert!(scenes.contains_key(story["startScene"].as_str().unwrap()));
        for scene in scenes.values() {
            for step in scene["steps"].as_array().unwrap() {
                if step["type"] == "goto" {
                    assert!(scenes.contains_key(step["scene"].as_str().unwrap()));
                }
                if step["type"] == "branch" {
                    for target in step["cases"].as_object().unwrap().values() {
                        assert!(scenes.contains_key(target.as_str().unwrap()));
                    }
                }
            }
        }
    }
}
