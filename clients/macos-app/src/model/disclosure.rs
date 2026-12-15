//! What Freefall tells people about the data it sends, and to whom. Ported
//! from `Disclosure.swift` (the parts the app shows).

use freefall_macos::brain_launch;

/// The company that receives data for a brain vendor; None when nothing
/// leaves the Mac (a local model, the scripted Demo).
pub fn company(vendor: &str) -> Option<&'static str> {
    Some(match vendor.to_lowercase().as_str() {
        "openrouter" => "OpenRouter",
        "openai" | "openai-realtime" | "realtime" | "chatgpt" | "codex" => "OpenAI",
        "anthropic" => "Anthropic",
        "gemini" | "gemini-live" | "gemini-computer-use" => "Google",
        "dashscope" | "qwen" | "qwen-omni" => "Alibaba Cloud",
        _ => return None,
    })
}

/// Who receives data: the planner's company, the Live model's (only while
/// Live is on) and OpenAI when its key is saved (speech-to-text, safety check).
pub fn recipients(provider: &str, live: Option<&str>, openai_key: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |n: Option<&str>| {
        if let Some(n) = n
            && !out.iter().any(|o| o == n)
        {
            out.push(n.to_string());
        }
    };
    add(company(brain_launch::provider(provider).vendor));
    if let Some(l) = live {
        add(company(l.split(':').next().unwrap_or("")));
    }
    if openai_key {
        add(Some("OpenAI"));
    }
    out
}

/// "OpenAI", "OpenAI and Google", "OpenRouter, Google and OpenAI".
pub fn list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The first-run text, shown once before any frame is sent.
pub fn first_run(recipients: &[String]) -> String {
    if recipients.is_empty() {
        return "Freefall reads your screen, your voice and the text of the app you are using on this Mac only, while it is running.".into();
    }
    format!(
        "Freefall sends your screen, your voice and the text of the app you are using to {}, while it is running.",
        list(recipients)
    )
}

/// The indicator sentence while connected.
pub fn indicator(recipients: &[String], active: bool) -> String {
    if recipients.is_empty() {
        "Your screen, voice and app text stay on this Mac".into()
    } else if active {
        format!("Sending your screen, voice and app text to {}", list(recipients))
    } else {
        format!("Shared with {} when you ask: your screen, voice and app text", list(recipients))
    }
}

/// True when every recipient was accepted (and the disclosure was accepted once).
pub fn covers(accepted: Option<&[String]>, recipients: &[String]) -> bool {
    accepted.is_some_and(|a| recipients.iter().all(|r| a.contains(r)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_who_receives_data() {
        assert_eq!(recipients("Demo", None, false), Vec::<String>::new());
        assert_eq!(recipients("OpenAI", Some("gemini-live:x"), true), ["OpenAI", "Google"]);
        assert_eq!(list(&["A".into(), "B".into(), "C".into()]), "A, B and C");
        assert!(first_run(&[]).contains("on this Mac only"));
        assert!(!covers(None, &[]));
        assert!(covers(Some(&["OpenAI".into()]), &["OpenAI".into()]));
        assert!(!covers(Some(&[]), &["OpenAI".into()]));
    }
}
