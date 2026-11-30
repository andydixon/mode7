mod story;
mod teletext;

// The story is compiled in, so the binary runs from anywhere.
const STORY_JSON: &str = include_str!("story.json");

fn main() {
    let story: serde_json::Value = match serde_json::from_str(STORY_JSON) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("story.json is invalid: {e}");
            std::process::exit(1);
        }
    };

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        teletext::restore();
        default_hook(info);
    }));

    let mut term = match teletext::Term::new() {
        Ok(t) => t,
        Err(e) => {
            teletext::restore();
            eprintln!("could not open terminal: {e}");
            std::process::exit(1);
        }
    };

    let result = story::run(&mut term, &story);
    if result.is_ok() {
        term.wait_enter(); // keep the closing message on screen until Enter
    }
    teletext::restore();
    if let Err(e) = result {
        eprintln!("FATAL ERROR: {e}");
        std::process::exit(1);
    }
}
