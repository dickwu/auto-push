use crate::config::{self, GenerateConfig};

// ---------------------------------------------------------------------------
// Built-in system prompts (used when no custom prompts are configured)
// ---------------------------------------------------------------------------

const SIMPLE_SYSTEM_PROMPT_BASE: &str = r#"You are a git commit message generator. Given a git diff, generate a concise, conventional commit message.

Rules:
- Output ONLY the commit message, nothing else"#;

const DETAILED_SYSTEM_PROMPT_BASE: &str = r#"You are a git commit message generator. Given a git diff that includes a merge, generate a conventional commit message.

Rules:
- Keep the first line concise
- Add a blank line then a body explaining what was merged and any conflicts resolved
- Body should be 2-5 lines max
- Output ONLY the commit message, nothing else"#;

// ---------------------------------------------------------------------------
// System prompt resolution with style suffix
// ---------------------------------------------------------------------------

fn resolve_system_prompt(
    base: &str,
    custom: Option<&str>,
    gen_config: &GenerateConfig,
    inject_style: bool,
) -> String {
    let prompt = custom.unwrap_or(base).to_string();
    if inject_style {
        format!(
            "{}{}",
            prompt,
            config::style_suffix(&gen_config.commit_style)
        )
    } else {
        prompt
    }
}

/// Build a system prompt from the generate config for use as a template variable.
///
/// When `detailed` is false, returns the simple commit message prompt (with style suffix).
/// When `detailed` is true, returns the detailed/merge commit prompt (with style suffix).
pub fn build_system_prompt(gen_config: &GenerateConfig, detailed: bool) -> String {
    if detailed {
        resolve_system_prompt(
            DETAILED_SYSTEM_PROMPT_BASE,
            gen_config.prompts.detailed.as_deref(),
            gen_config,
            true,
        )
    } else {
        resolve_system_prompt(
            SIMPLE_SYSTEM_PROMPT_BASE,
            gen_config.prompts.simple.as_deref(),
            gen_config,
            true,
        )
    }
}

pub fn timeout(config: &GenerateConfig) -> Option<std::time::Duration> {
    match config.timeout_secs {
        0 if config.fallback_message.is_some() => Some(std::time::Duration::from_secs(60)),
        0 => None,
        n => Some(std::time::Duration::from_secs(n)),
    }
}

/// Match provider diagnostics at the start of the response. A legitimate
/// commit about fixing a rate limit must remain usable.
pub fn validate_response(output: &str) -> anyhow::Result<String> {
    let cleaned = crate::sanitize::clean_text(output);
    let message = cleaned.trim();
    if message.is_empty() {
        anyhow::bail!("empty generation output");
    }
    let first = message
        .lines()
        .next()
        .unwrap_or_default()
        .to_lowercase()
        .replace('’', "'");
    let error_object = message.starts_with('{')
        && serde_json::from_str::<serde_json::Value>(message).is_ok_and(|data| {
            !data["error"].is_null() || data["type"] == "error" || data["is_error"] == true
        });
    if error_object
        || [
            "you've hit your",
            "you have hit your",
            "you've reached your",
            "you have reached your",
            "you exceeded your",
            "quota exceeded",
            "quota limit",
            "exceeded your current quota",
            "usage cap reached",
            "insufficient_quota",
            "usage limit",
            "out of credits",
            "weekly limit",
            "rate limit",
            "rate_limit_error",
            "rate_limit_exceeded",
            "claude usage limit",
            "credit balance is too low",
            "your credit balance",
            "too many requests",
            "http 429",
            "api error",
            "error:",
            "error generating",
            "failed to generate",
            "authentication failed",
            "not logged in",
            "invalid api key",
            "please run /login",
            "configure an ai provider in .auto-push.json",
            "no ai provider detected",
        ]
        .iter()
        .any(|prefix| first.starts_with(prefix))
    {
        anyhow::bail!("provider quota or error response");
    }
    Ok(message.to_owned())
}

pub fn message(
    template: &str,
    vars: &std::collections::HashMap<String, String>,
) -> anyhow::Result<String> {
    for (_, _, expr) in crate::template::scan_template_expressions(template) {
        crate::template::resolve_expression(expr, vars)?;
    }
    let rendered = crate::template::render_raw(template, vars);
    if rendered.trim().is_empty() || rendered.contains('\0') {
        anyhow::bail!("commit message template is empty or invalid");
    }
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn fallback_has_a_default_deadline() {
        let mut config = GenerateConfig::default();
        assert_eq!(timeout(&config), None);
        config.fallback_message = Some("release".into());
        assert_eq!(timeout(&config), Some(Duration::from_secs(60)));
        config.timeout_secs = 1;
        assert_eq!(timeout(&config), Some(Duration::from_secs(1)));
    }

    #[test]
    fn provider_diagnostics_are_not_commit_messages() {
        for text in [
            "\x1b[31mYou've hit your weekly limit · resets 3pm",
            "API Error: 429",
            r#"{"type":"error","error":{"type":"rate_limit_error"}}"#,
            "Rate limit exceeded",
            " \n",
            "You’ve reached your limit",
        ] {
            assert!(validate_response(text).is_err(), "{text}");
        }
        let valid = "fix: handle rate limit exceeded\n\nKeep retrying.";
        assert_eq!(validate_response(valid).unwrap(), valid);
    }

    #[test]
    fn template_requires_all_variables() {
        assert!(message("release: {{ missing }}", &Default::default()).is_err());
        assert!(message(" ", &Default::default()).is_err());
    }
}
