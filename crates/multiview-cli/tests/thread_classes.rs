//! Every thread of the engine enters a class when it starts (#1156). One that does not
//! has the niceness of whatever thread started it, which can be the output clock's.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};

/// Starts without a class: how many a file has, exactly, and why.
const PLAIN: &[(&str, usize)] = &[
    // The clock threads: they are raised at their first wait for a tick.
    ("multiview-engine/src/clock_thread.rs", 2),
    ("multiview-engine/src/output_lane.rs", 1),
    ("multiview-engine/src/programset.rs", 1),
    // They work for the thread that starts them, which waits for them: its niceness is
    // the right one. Two pools (and their start in tests) and three short scopes.
    ("multiview-compositor/src/pipeline.rs", 2),
    ("multiview-compositor/src/overlay/subpass.rs", 2),
    ("multiview-compositor/src/overlay/color_memo.rs", 1),
    ("multiview-cli/src/captions.rs", 1),
    ("multiview-cli/src/hls_fetch.rs", 1),
    // Helpers of tests, and stand-ins that end at once.
    ("multiview-cli/src/hls_fetch/mixed_origins.rs", 2),
    ("multiview-cli/src/pipeline.rs", 5),
    // Being rewritten for #1156; the layout thread lowers itself.
    ("multiview-cli/src/output_lanes.rs", 2),
    ("multiview-cli/src/output_routing.rs", 2),
    ("multiview-cli/src/routing_aux.rs", 2),
];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// `text` without comments and without the items that only tests have. Relies on
/// rustfmt: such an item begins and ends in the first column.
fn production(text: &str) -> Vec<&str> {
    let (mut out, mut skipping, mut pending) = (Vec::new(), false, false);
    for line in text.lines() {
        if skipping {
            skipping = !line.starts_with('}');
        } else if line.starts_with("#[cfg(") && line.contains("test") && !line.contains("not(test")
        {
            pending = true;
        } else if pending {
            // Further attributes and a signature over several lines come first.
            if !line.starts_with([' ', '#', '/']) && line.ends_with('{') {
                (pending, skipping) = (false, true);
            } else if line.ends_with([';', '}']) {
                pending = false;
            }
        } else if !line.trim_start().starts_with("//") {
            out.push(line);
        }
    }
    out
}

/// How often `text` starts a thread, or a pool, without a class.
fn plain_starts(text: &str) -> usize {
    let lines = production(text);
    let plain = |at: usize| {
        let line = lines[at];
        if line.contains("thread::Builder::new()") {
            let near = lines[at..lines.len().min(at + 14)].join("\n");
            let first = |what: &str| near.find(what).unwrap_or(usize::MAX);
            return first(".spawn(").min(first(".spawn_scoped(")) < first(".spawn_as(");
        }
        line.contains("thread::spawn(")
            || line.contains("ThreadPoolBuilder::new()")
            || line.contains("scope.spawn(")
    };
    (0..lines.len()).filter(|at| plain(*at)).count()
}

#[test]
fn every_thread_enters_a_class() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut wrong = Vec::new();
    for name in ["cli", "engine", "compositor", "output"] {
        let mut files = Vec::new();
        sources(&crates.join(format!("multiview-{name}/src")), &mut files);
        assert!(files.len() > 5, "{name}");
        for file in files {
            let short = file.strip_prefix(crates).unwrap().display().to_string();
            if short.contains("test") {
                continue;
            }
            let found = plain_starts(&std::fs::read_to_string(&file).unwrap());
            let known = PLAIN
                .iter()
                .find(|(name, _)| *name == short)
                .map_or(0, |(_, count)| *count);
            if found != known {
                wrong.push(format!("{short}: {found}, expected {known}"));
            }
        }
    }
    assert!(wrong.is_empty(), "use spawn_as with a class: {wrong:#?}");
}

#[test]
fn a_plain_start_is_found_in_every_form() {
    let builder =
        "fn a() {\n    std::thread::Builder::new()\n        .name(n)\n        .spawn(f)\n}\n";
    assert_eq!(plain_starts(builder), 1);
    assert_eq!(
        plain_starts(&builder.replace(".spawn(", ".spawn_as(c, ")),
        0
    );
    let late = "let b = std::thread::Builder::new().name(n);\nb.spawn(f)";
    assert_eq!(plain_starts(late), 1);
    for form in [
        "std::thread::spawn(f)",
        "scope.spawn(f)",
        "rayon_core::ThreadPoolBuilder::new()",
    ] {
        assert_eq!(plain_starts(form), 1, "{form}");
        assert_eq!(plain_starts(&format!("// {form}")), 0);
    }
    // Code after a test module counts, the module itself does not.
    let module = format!(
        "#[cfg(test)]\nmod tests {{\n{}\n}}\n",
        "    thread::spawn(f);"
    );
    assert_eq!(plain_starts(&module), 0);
    assert_eq!(plain_starts(&(module + builder)), 1);
}
