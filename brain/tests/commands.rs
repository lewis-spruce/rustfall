//! Port of tests/test_commands.py.

use rustfall_brain::commands::{Args, Command, LineOpts, LineParser, PIXELS, Parsed, parse_all, parse_line};

fn p(line: &str) -> Option<Parsed> {
    parse_line(line, LineOpts::default())
}

fn cmd(line: &str) -> Command {
    match p(line) {
        Some(Parsed::Command(c)) => c,
        other => panic!("{line}: {other:?}"),
    }
}

fn rejected(line: &str, opts: LineOpts) -> bool {
    matches!(parse_line(line, opts), Some(Parsed::Rejected(_)))
}

fn text(t: &str) -> Args {
    Args::Text { text: t.into() }
}

fn keys(k: &[&str]) -> Vec<String> {
    k.iter().map(|s| s.to_string()).collect()
}

#[test]
fn numeric_bounds() {
    for prefix in ["wait ", "click 0 0 x", "task activate ", "scroll 0 0 0 "] {
        assert!(rejected(&format!("{prefix}{}", "9".repeat(5000)), LineOpts::default()), "{prefix}");
    }
    assert_eq!(cmd("move 2.5 3.5").args, Args::Xy { x: 2, y: 4 });
}

#[test]
fn cut_off_quoted_text_is_rejected() {
    for line in ["type \"rm -rf ~/Doc", "say \"half", "type 'x", "type \"", "done \"all good", "task add \"x"] {
        match p(line) {
            Some(Parsed::Rejected(r)) => assert!(r.reason.contains("unterminated"), "{line}: {}", r.reason),
            other => panic!("{line}: {other:?}"),
        }
    }
    assert_eq!(cmd(r#"type "say \"hi\"""#).args, text("say \"hi\""));
    assert_eq!(cmd("say 'it's fine'").args, text("it's fine"));
    assert_eq!(cmd("say don't stop").args, text("don't stop"));
}

#[test]
fn basic_verbs() {
    assert_eq!(cmd("move 10 20").args, Args::Xy { x: 10, y: 20 });
    assert_eq!(cmd("click 5 6").args, Args::Click { x: 5, y: 6, button: "left".into(), count: 1 });
    assert_eq!(cmd("click 5 6 right x2").args, Args::Click { x: 5, y: 6, button: "right".into(), count: 2 });
    assert_eq!(cmd("double 1 2").verb, "double");
    assert_eq!(cmd("drag 1 2 3 4").args, Args::Line { x1: 1, y1: 2, x2: 3, y2: 4 });
    assert_eq!(cmd("scroll 100 200 0 300").args, Args::Scroll { x: 100, y: 200, dx: 0, dy: 300 });
    assert_eq!(cmd("type \"hello world\"").args, text("hello world"));
    assert_eq!(cmd("press cmd+shift+t").args, Args::Keys { keys: keys(&["cmd", "shift", "t"]) });
    assert_eq!(cmd("press Enter").args, Args::Keys { keys: keys(&["return"]) });
    assert_eq!(cmd("hold shift").args, Args::Key { key: "shift".into(), modifier: Some(true), button: None });
    assert_eq!(cmd("release shift").key(), Some("shift"));
    assert_eq!(cmd("wait 250").args, Args::Wait { ms: 250 });
    assert_eq!(cmd("inspect 1 2 30 40").args, Args::Rect { x: 1, y: 2, w: 30, h: 40 });
    assert_eq!(cmd("say \"on it\"").args, text("on it"));
    assert_eq!(cmd("done \"searched\"").args, text("searched"));
    assert_eq!(cmd("note \"remember\"").args, text("remember"));
    assert_eq!(cmd("task add \"buy milk\"").args, Args::TaskAdd { text: "buy milk".into() });
    assert_eq!(cmd("task activate 3").args, Args::TaskRef { op: "activate".into(), id: 3 });
    assert_eq!(cmd("task done 3").args, Args::TaskRef { op: "done".into(), id: 3 });
}

fn xy(c: &Command) -> (i64, i64) {
    match c.args {
        Args::Click { x, y, .. } | Args::Xy { x, y } => (x, y),
        _ => panic!("{c:?}"),
    }
}

#[test]
fn lenient_forms() {
    assert_eq!(xy(&cmd("- click 10, 20")).0, 10);
    assert_eq!(xy(&cmd("1. click(10, 20)")).1, 20);
    assert_eq!(cmd("`press cmd+l`").keys(), keys(&["cmd", "l"]));
    assert_eq!(cmd("click 10.6 20.2").args, Args::Click { x: 11, y: 20, button: "left".into(), count: 1 });
    assert_eq!(cmd("type \u{201c}smart quotes\u{201d}").text(), Some("smart quotes"));
    assert_eq!(cmd("type \"line\\nbreak \\\"q\\\"\"").text(), Some("line\nbreak \"q\""));
    assert_eq!(cmd("press cmd + l").keys(), keys(&["cmd", "l"]));
    assert_eq!(cmd("hotkey cmd+t").verb, "press");
    assert_eq!(cmd("doubleclick 3 4").verb, "double");
}

#[test]
fn prose_is_ignored() {
    for line in
        ["I will open the browser now.", "Move the mouse to the search box", "Type the query into the box", "", "# comment"]
    {
        assert_eq!(p(line), None, "{line}");
    }
}

#[test]
fn rejections() {
    let d = LineOpts::default;
    assert!(rejected("click 10", d()));
    assert!(rejected("press cmd+notakey", d()));
    assert!(rejected("wait 999999", d()));
    assert!(rejected("click 2000 10", LineOpts::size(1280, 800)));
    assert!(rejected("click 1 2 sideways", d()));
    assert!(rejected("task activate abc", d()));
    assert!(rejected("type \"\"", d()));
}

fn verbs(out: &[Parsed]) -> Vec<String> {
    out.iter().map(|p| p.command().expect("command").verb.clone()).collect()
}

#[test]
fn incremental_parser_emits_only_complete_lines() {
    let mut p = LineParser::pixels(Some(1280), Some(800));
    assert!(p.feed("click 1").is_empty());
    assert!(!p.feed("0 20\npre").is_empty());
    assert_eq!(p.buffer, "pre");
    let out = p.feed("ss return\ntype \"a");
    assert_eq!(verbs(&out), vec!["press"]);
    let out = p.feed("b\"\n");
    assert_eq!(out[0].command().unwrap().text(), Some("ab"));
    assert!(p.flush().is_empty());
}

#[test]
fn code_fences_and_flush() {
    let out = parse_all("```\nclick 1 2\npress return\n```\ndone \"ok\"", None, None, PIXELS, None).unwrap();
    assert_eq!(verbs(&out), vec!["click", "press", "done"]);
    assert_eq!(out.iter().map(|p| p.command().unwrap().index).collect::<Vec<_>>(), vec![0, 1, 2]);
}

#[test]
fn lines_glued_after_a_closing_quote_are_split() {
    use rustfall_brain::commands::unglue;
    assert_eq!(unglue(r#"open "Slack"say "Hi Jack""#), [r#"open "Slack""#, r#"say "Hi Jack""#]);
    assert_eq!(unglue(r#"open "Notes"open "Notes""#), [r#"open "Notes""#, r#"open "Notes""#]);
    // A verb inside quoted text stays put.
    assert_eq!(unglue(r#"type "please say hi""#), [r#"type "please say hi""#]);
    assert_eq!(unglue(r#"type "a \"say\" b""#), [r#"type "a \"say\" b""#]);
    assert_eq!(unglue("click 1 2"), ["click 1 2"]);
    let mut p = LineParser::pixels(Some(100), Some(100));
    let cmds: Vec<_> = p
        .feed("open \"Slack\"say \"Hi\"\n")
        .into_iter()
        .filter_map(|c| match c {
            Parsed::Command(c) => Some(c.raw),
            _ => None,
        })
        .collect();
    assert_eq!(cmds, [r#"open "Slack""#, r#"say "Hi""#]);
}

#[test]
fn lines_glued_after_a_number_or_a_key_name_are_split() {
    use rustfall_brain::commands::unglue;
    assert_eq!(unglue("wait 7000press return"), ["wait 7000", "press return"]);
    assert_eq!(unglue("click 10 20type \"hi\""), ["click 10 20", "type \"hi\""]);
    assert_eq!(unglue(r#"press returntype "https://lichess.org""#), ["press return", r#"type "https://lichess.org""#]);
    assert_eq!(unglue("press cmd+tab"), ["press cmd+tab"]);
    assert_eq!(unglue("press returnwait 500"), ["press return", "wait 500"]);
    // The closing-quote split still works beside them.
    assert_eq!(unglue(r#"open "Zen"press cmd+t"#), [r#"open "Zen""#, "press cmd+t"]);
    // Nothing else is touched.
    for l in ["press end", "press home", "scroll 10 10 0 300", "press cmd+shift+t", "wait 100", r#"type "wait 7000press x""#] {
        assert_eq!(unglue(l), [l], "{l}");
    }
}

#[test]
fn glued_lines_reach_the_parser_as_separate_commands() {
    let mut p = LineParser::pixels(Some(100), Some(100));
    let raws: Vec<String> = p
        .feed("open \"Zen\"press cmd+t\ntype \"https://lichess.org\"press return\nwait 7000wait 7000\n")
        .into_iter()
        .filter_map(|c| c.command().map(|c| c.raw.clone()))
        .collect();
    assert_eq!(raws, ["open \"Zen\"", "press cmd+t", "type \"https://lichess.org\"", "press return", "wait 7000", "wait 7000"]);
}
