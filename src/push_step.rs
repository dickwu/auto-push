//! Classify saved commands without executing shell code. Only a complete,
//! literal upstream push can be replaced or recovered by a remote proof.
use crate::config::{AppConfig, Builtin, PipelineCommand};
use crate::git::{self, Upstream};
use crate::{paths, template};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Builtin,
    Plain,
    Custom,
    Auxiliary,
    None,
}

impl Kind {
    pub fn upstream(self) -> bool {
        matches!(self, Self::Builtin | Self::Plain | Self::Custom)
    }
}

/// Share the same decision between diagnostics, validation and execution.
pub struct Plan<'a> {
    pub step: &'a PipelineCommand,
    pub kind: Kind,
    pub mismatch: Option<String>,
}

fn legacy(step: &PipelineCommand) -> bool {
    let default_command = step.command.as_deref() == Some("git")
        && step.args.as_ref().is_some_and(|args| {
            args == &["push"]
                || args == &["push", "origin", "{{ branch }}"]
                || args == &["push", "{{ upstream_remote }}", "{{ push_refspec }}"]
        })
        || matches!(
            step.run.as_deref(),
            Some(
                "git push"
                    | "git push origin {{ branch }}"
                    | "git push {{ remote }} {{ branch }}"
                    | "git push {{ upstream_remote }} {{ push_refspec }}"
            )
        );
    default_command
        && matches!(
            step.on_error.as_deref(),
            None | Some(
                "sleep 2 && git push origin {{ branch }}"
                    | "sleep 2 && git pull {{ upstream_remote }} {{ upstream_branch }} && git push {{ upstream_remote }} {{ push_refspec }}"
            )
        )
}

fn literal(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '@' | '%' | '+'))
}

/// A shell lexer alone cannot distinguish 'git push' from 'env X=1 git
/// push', redirections, background jobs or a hidden command substitution.
fn commands(step: &PipelineCommand, vars: &HashMap<String, String>) -> (Vec<Vec<String>>, bool) {
    // Only resolve immutable Git names. Captures, CLI variables and shell
    // expansions can change what the command does and must stay custom.
    let git_vars = [
        "branch",
        "remote",
        "upstream_remote",
        "upstream_branch",
        "push_refspec",
    ]
    .into_iter()
    .filter_map(|name| vars.get(name).map(|v| (name.to_owned(), v.clone())))
    .collect();
    if let Some(cmd) = &step.command {
        let mut words = vec![cmd.clone()];
        words.extend(
            step.args
                .iter()
                .flatten()
                .map(|arg| template::render_raw(arg, &git_vars)),
        );
        return (vec![words], true);
    }
    let script = template::render_shell(step.run.as_deref().unwrap_or_default(), &git_vars);
    let script = script.trim();
    let commands = template::shell_commands(script);
    let plain = commands.len() == 1
        && script.split_whitespace().next() == Some("git")
        && script
            .chars()
            .all(|c| c.is_alphanumeric() || "_-./@%+: \t'\"".contains(c))
        && !script.contains("''")
        && !script.contains("\"\"");
    (commands, plain)
}

enum Destination {
    Upstream,
    Branch(String),
    Other,
    Dynamic,
}

/// Recognize options whose values are not refspecs. Even understood options
/// make this a custom push: they must reach Git exactly as written.
fn positionals(args: &[String]) -> Option<Vec<&str>> {
    let mut rest = args.iter().map(String::as_str);
    let mut values = Vec::new();
    while let Some(arg) = rest.next() {
        match arg {
            "-o" | "--push-option" => {
                rest.next()?;
            }
            "--" => {
                values.extend(rest);
                break;
            }
            "-q" | "--quiet" | "-v" | "--verbose" | "--porcelain" | "-u" | "--set-upstream" => {}
            _ if arg.starts_with("--push-option=") || arg.starts_with("-o") => {}
            // Tags, deletions, --all and unknown options never establish
            // delivery of the current branch.
            _ if arg.starts_with('-') => return None,
            _ => values.push(arg),
        }
    }
    Some(values)
}

/// push.default=upstream does not override a configured push remote or
/// refspec. Never use the tracking branch as proof for a different route.
fn has_custom_route(args: &[&str], target: &Upstream, local: &str) -> bool {
    let setting = |key: &str| git::run_git(&["config", "--get", key]).ok();
    if args.is_empty()
        && setting(&format!("branch.{local}.pushRemote"))
            .or_else(|| setting("remote.pushDefault"))
            .is_some_and(|remote| remote != target.remote)
    {
        return true;
    }
    args.get(1).is_none_or(|spec| !spec.contains(':'))
        && setting(&format!("remote.{}.push", target.remote)).is_some()
}

fn destination(args: &[&str], target: &Upstream, local: &str) -> Destination {
    let Some((&remote, specs)) = args.split_first() else {
        return Destination::Upstream;
    };
    if remote.contains(['$', '`', '{']) {
        return Destination::Dynamic;
    }
    if remote != target.remote {
        return Destination::Other;
    }
    let spec = match specs {
        [] => return Destination::Upstream,
        [spec] => *spec,
        _ if specs.iter().any(|s| s.contains("{{")) => return Destination::Dynamic,
        _ => return Destination::Other,
    };
    let (source, dest) = spec.split_once(':').unwrap_or((spec, spec));
    if !literal(dest) {
        return Destination::Dynamic;
    }
    // Leave deploy mappings, deletion and non-branch refs to the user's Git.
    if spec.contains(':') && source != "HEAD"
        || dest.starts_with("refs/") && !dest.starts_with("refs/heads/")
    {
        return Destination::Other;
    }
    let branch = if spec == "HEAD" {
        local
    } else {
        dest.strip_prefix("refs/heads/").unwrap_or(dest)
    };
    if branch != target.branch {
        // Unqualified refspecs can also name an existing tag.
        if spec == dest
            && !dest.starts_with("refs/")
            && git::run_git_check(&[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/tags/{dest}"),
            ])
            .is_ok_and(|(_, _, ok)| ok)
        {
            return Destination::Other;
        }
        return Destination::Branch(branch.to_owned());
    }
    if source == "HEAD" || source.strip_prefix("refs/heads/").unwrap_or(source) == local {
        Destination::Upstream
    } else {
        // A different local branch is not proof of delivery of HEAD.
        Destination::Other
    }
}

pub fn prepare<'a>(
    commands: &'a [PipelineCommand],
    config: &AppConfig,
    target: &Upstream,
    vars: &HashMap<String, String>,
) -> Vec<Plan<'a>> {
    commands
        .iter()
        .map(|step| inspect(step, config, target, vars))
        .collect()
}

fn inspect<'a>(
    step: &'a PipelineCommand,
    config: &AppConfig,
    target: &Upstream,
    vars: &HashMap<String, String>,
) -> Plan<'a> {
    let plan = |kind| Plan {
        step,
        kind,
        mismatch: None,
    };
    if step.builtin == Some(Builtin::Push) {
        return plan(Kind::Builtin);
    }
    if step.name != "push" && !paths::git_step(step, "push") {
        return plan(Kind::None);
    }
    let (commands, single) = commands(step, vars);
    let local = vars.get("branch").map_or("", String::as_str);
    for words in &commands {
        if matches!(words.first().map(String::as_str), Some("cd" | "pushd"))
            || matches!(words.as_slice(), [cmd, opt, ..] if cmd == "git" && opt == "-C")
        {
            return plan(Kind::Auxiliary);
        }
        let [git, verb, args @ ..] = words.as_slice() else {
            continue;
        };
        if git != "git" || verb != "push" {
            continue;
        }
        let Some(values) = positionals(args) else {
            return plan(Kind::Auxiliary);
        };
        let single = single && values.len() == args.len();
        let main = single && step.name == "push";
        let policy = config.push_policy.is_some() || config.expected_base.is_some();
        let upgrade = main && legacy(step);
        match destination(&values, target, local) {
            Destination::Upstream if has_custom_route(&values, target, local) => {
                return plan(Kind::Auxiliary);
            }
            Destination::Upstream if upgrade || main && policy => return plan(Kind::Builtin),
            // Without a refspec, Git must actually have this upstream.
            // The default target chosen for an untracked branch is not proof
            // of what an arbitrary bare push attempted.
            Destination::Upstream
                if single
                    && (values.len() == 2
                        || git::upstream(local).is_ok_and(|up| up.as_ref() == Some(target))) =>
            {
                return plan(Kind::Plain);
            }
            Destination::Upstream | Destination::Dynamic => return plan(Kind::Custom),
            Destination::Branch(branch) if main => {
                // A plain HEAD:<branch> on this remote is the legacy explicit
                // policy override. Never retarget a deploy mapping or a tag.
                let replace =
                    upgrade || policy && args.last().is_some_and(|s| s.starts_with("HEAD:"));
                return Plan {
                    step,
                    kind: if replace {
                        Kind::Builtin
                    } else {
                        Kind::Auxiliary
                    },
                    mismatch: Some(branch),
                };
            }
            _ => return plan(Kind::Auxiliary),
        }
    }
    // An opaque push script may be verified on success, but a failure must
    // never be excused just because an earlier SHA is already on the server.
    plan(Kind::Custom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspecting_retry_commands_and_refspecs_does_not_consume_option_values_as_remotes() {
        let target = Upstream {
            remote: "upstream".into(),
            branch: "master".into(),
        };
        let (words, single) = commands(
            &PipelineCommand {
                run: Some("sleep 2 && git push -o ci.skip upstream HEAD:refs/heads/master".into()),
                ..Default::default()
            },
            &HashMap::new(),
        );
        assert!(!single);
        let args = positionals(&words[1][2..]).unwrap();
        assert_eq!(args, ["upstream", "HEAD:refs/heads/master"]);
        assert!(matches!(
            destination(&args, &target, "rel-1"),
            Destination::Upstream
        ));
        assert!(
            matches!(destination(&["upstream","HEAD:wrong"],&target,"rel-1"),Destination::Branch(name) if name=="wrong")
        );
    }

    #[test]
    fn a_push_policy_never_replaces_shell_control_flow_or_dynamic_destinations() {
        let config = AppConfig {
            push_policy: Some(crate::config::PushPolicy::Fail),
            ..Default::default()
        };
        let target = Upstream {
            remote: "origin".into(),
            branch: "main".into(),
        };
        let vars = HashMap::from([
            ("branch".into(), "main".into()),
            ("dest".into(), "HEAD:main".into()),
        ]);
        for (run, expected) in [
            ("git push origin HEAD:main", Kind::Builtin),
            ("git push origin HEAD:main && false", Kind::Custom),
            ("git push origin HEAD:main >log", Kind::Auxiliary),
            ("git push origin {{ dest }}", Kind::Custom),
            ("git push origin main:production", Kind::Auxiliary),
            ("git push origin --tags", Kind::Auxiliary),
            ("cd ../lib && git push origin HEAD:main", Kind::Auxiliary),
            ("git -C ../lib push origin main", Kind::Auxiliary),
        ] {
            let step = PipelineCommand {
                name: "push".into(),
                run: Some(run.into()),
                ..Default::default()
            };
            let plan = inspect(&step, &config, &target, &vars);
            assert_eq!(plan.kind, expected, "{run}");
            assert_eq!(plan.mismatch, None);
        }
    }
}
