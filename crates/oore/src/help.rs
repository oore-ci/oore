//! The command tree as people and agents see it: grouped commands, examples,
//! and the guide each command belongs to.

use clap::{Arg, Command, CommandFactory};

use crate::cli_contract::EXIT_CODES_HELP;

/// The commands by what they are for, in the order `oore --help` shows them.
const GROUPS: &[(&str, &[&str])] = &[
    ("Find your way", &["next", "find", "docs", "commands"]),
    (
        "Apps and pipelines",
        &[
            "app", "init", "import", "pipeline", "secret", "signing", "store",
        ],
    ),
    ("Builds", &["build", "artifact", "tester"]),
    ("Releases", &["release", "promote", "notes"]),
    (
        "Your Oore",
        &[
            "login", "logout", "whoami", "status", "config", "user", "token", "approval", "api",
            "mcp",
        ],
    ),
    (
        "Install and run Oore",
        &[
            "install",
            "setup",
            "runner",
            "doctor",
            "update",
            "backup",
            "recovery",
            "frontend",
            "uninstall",
            "version",
            "completions",
        ],
    ),
];

/// Ready commands for the ones whose flags alone do not show how they fit
/// together. A test runs each through the parser.
const EXAMPLES: &[(&str, &[&str])] = &[
    (
        "find",
        &[
            "oore find \"invite a teammate\"",
            "oore find \"connect google play\" --json",
        ],
    ),
    ("docs", &["oore docs", "oore docs signing-ios"]),
    (
        "app add",
        &[
            "oore app add",
            "oore app add zerodha/kite --name Kite",
            "oore app add ~/projects/kite",
        ],
    ),
    (
        "pipeline update",
        &[
            "oore pipeline update Kite/Nightly --disable",
            "oore pipeline update Kite/Release --config-file .oore.release.yaml",
        ],
    ),
    (
        "runner update",
        &["oore runner update \"Mac mini\" --labels release,xcode-26 --max-builds 2"],
    ),
    (
        "import",
        &[
            "oore import",
            "oore import --from bitrise --app Kite",
            "oore import --print",
            "oore import ~/projects/kite --json",
        ],
    ),
    (
        "store connect",
        &[
            "oore store connect google-play --app Kite --key play.json",
            "oore store connect app-store --app Kite --key AuthKey_ABC123.p8 --issuer-id 69a6de70-0000-0000-0000-000000000000",
            "oore store connect firebase --app Kite --android-app-id 1:123:android:abc",
        ],
    ),
    (
        "build run",
        &[
            "oore build run --app Kite --wait",
            "oore build run --pipeline Kite/Android --branch main --workflow release",
        ],
    ),
    (
        "build list",
        &[
            "oore build list --app Kite --status failed",
            "oore build list --branch main --json",
        ],
    ),
    (
        "build show",
        &["oore build show 12", "oore build show Kite#12"],
    ),
    (
        "build why",
        &["oore build why latest", "oore build why Kite#12 --json"],
    ),
    (
        "build logs",
        &[
            "oore build logs 12 --step test --tail 50",
            "oore build logs latest -f",
        ],
    ),
    (
        "build watch",
        &["oore build watch latest", "oore build watch 12 --store"],
    ),
    (
        "build retry-step",
        &["oore build retry-step 12 --step publish-play"],
    ),
    (
        "build send",
        &[
            "oore build send 12 --to internal",
            "oore build send Kite#12 --to testflight --group QA",
            "oore build send latest --to production --rollout 5",
        ],
    ),
    (
        "runner join",
        &["oore runner join https://ci.example.com K7QF-2MXD"],
    ),
    (
        "build install-link",
        &["oore build install-link latest --platform android"],
    ),
    (
        "build approve",
        &["oore build approve 12", "oore build approve Kite#12"],
    ),
    ("build share", &["oore build share latest --group QA"]),
    (
        "secret set",
        &[
            "oore secret set SENTRY_DSN --app Kite < dsn.txt",
            "oore secret set API_KEY --pipeline Kite/Android --from-env API_KEY",
        ],
    ),
    ("secret list", &["oore secret list --app Kite"]),
    (
        "signing add",
        &[
            "oore signing add --app Kite --name upload-key --keystore upload.jks --alias upload",
            "oore signing add --app Kite --name app-store --p12 dist.p12 --profile Kite.mobileprovision",
        ],
    ),
    (
        "tester group create",
        &["oore tester group create --name QA --member dana@example.com"],
    ),
    (
        "user invite",
        &["oore user invite dana@example.com --role developer --app Kite"],
    ),
    (
        "app member add",
        &["oore app member add dana@example.com --app Kite"],
    ),
    (
        "token create",
        &[
            "oore token create --name claude-code --app Kite",
            "oore token create --name release-bot --ability release-operate --ask-first release-manage",
        ],
    ),
    ("whoami", &["oore whoami", "oore whoami --json"]),
    (
        "approval approve",
        &["oore approval approve 38f135eb-3bfc-4d0e-b4d6-94c08d5e713a"],
    ),
    (
        "token rotate",
        &[
            "oore token rotate 38f135eb-3bfc-4d0e-b4d6-94c08d5e713a",
            "oore token rotate 38f135eb-3bfc-4d0e-b4d6-94c08d5e713a --keep-old --expires 30d",
        ],
    ),
    (
        "release raise",
        &["oore release raise rel_1 --to 20 --dry-run"],
    ),
    (
        "release freeze set",
        &["oore release freeze set --app Kite --reason \"Sale weekend\""],
    ),
    (
        "notes set",
        &["oore notes set --app Kite --version 2.5.1 --text \"Faster sync\""],
    ),
    (
        "pipeline validate",
        &[
            "oore pipeline validate",
            "oore pipeline validate --app Kite",
        ],
    ),
];

/// The whole CLI.
pub(crate) fn command() -> Command {
    let root = <crate::Cli as CommandFactory>::command();
    let template = format!(
        "{{about}}\n\nLooking for something? `oore find \"what you want to do\"` finds the command, API\n\
         operation or guide for it. Every command takes --help and --json.\n\n\
         {{usage-heading}} {{usage}}\n\n{}Options:\n{{options}}{{after-help}}",
        groups(&root)
    );
    decorate(root, "")
        .help_template(template)
        .after_help(EXIT_CODES_HELP)
}

fn groups(root: &Command) -> String {
    let mut out = String::new();
    for (title, names) in GROUPS {
        out.push_str(&format!("{title}:\n"));
        for name in *names {
            let about = root
                .find_subcommand(name)
                .and_then(Command::get_about)
                .map(ToString::to_string)
                .unwrap_or_default();
            out.push_str(&format!("  {name:<12} {about}\n"));
        }
        out.push('\n');
    }
    out
}

/// Adds what the derived commands cannot say themselves.
fn decorate(mut command: Command, path: &str) -> Command {
    let names: Vec<String> = command
        .get_subcommands()
        .map(|sub| sub.get_name().to_string())
        .collect();
    for name in names {
        let path = format!("{path} {name}").trim().to_string();
        command = command.mut_subcommand(name, |sub| decorate(sub, &path));
    }
    command = command.mut_args(tidy);
    let own = command.get_after_help().map(ToString::to_string);
    let after: Vec<String> = own
        .into_iter()
        .chain(examples_text(path))
        .chain(guides_text(path))
        .collect();
    if after.is_empty() || path.is_empty() {
        return command;
    }
    command.after_help(after.join("\n\n"))
}

/// The flags every command shares go last, under their own heading, and help
/// never prints a value from the environment: one of them is the token.
fn tidy(arg: Arg) -> Arg {
    let arg = arg.hide_env_values(true);
    match arg.get_id().as_str() {
        "color" | "headers" | "daemon_url" | "token" if arg.get_long().is_some() => {
            arg.help_heading("Connection and output")
        }
        _ => arg,
    }
}

pub(crate) fn examples(path: &str) -> &'static [&'static str] {
    EXAMPLES
        .iter()
        .find(|(command, _)| *command == path)
        .map_or(&[], |(_, examples)| examples)
}

fn examples_text(path: &str) -> Option<String> {
    let examples = examples(path);
    (!examples.is_empty()).then(|| format!("Examples:\n  {}", examples.join("\n  ")))
}

fn guides_text(path: &str) -> Option<String> {
    let guides: Vec<String> = oore_ops::guides::of_command(path)
        .iter()
        .map(|guide| format!("oore docs {:<16} {}", guide.topic, guide.title))
        .collect();
    (!guides.is_empty()).then(|| format!("Guides:\n  {}", guides.join("\n  ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The arguments of a shell command: quotes group words, and a redirect
    /// ends it.
    fn arguments(line: &str) -> Vec<String> {
        let mut words = vec![String::new()];
        let mut quoted = false;
        for c in line.split(" < ").next().unwrap_or_default().chars() {
            match c {
                '"' => quoted = !quoted,
                ' ' if !quoted => words.push(String::new()),
                c => words.last_mut().unwrap().push(c),
            }
        }
        words
    }

    #[test]
    fn examples_are_valid_commands() {
        for (path, examples) in EXAMPLES {
            for example in *examples {
                assert!(example.starts_with(&format!("oore {path}")), "{example}");
                if let Err(error) = command().try_get_matches_from(arguments(example)) {
                    panic!("{example}: {error}");
                }
            }
        }
    }

    #[test]
    fn commands_in_guides_exist() {
        use clap::error::ErrorKind;
        for guide in oore_ops::guides::GUIDES.iter() {
            let text = crate::find_command::guide_text(guide);
            for code in text.split('`').skip(1).step_by(2) {
                if !code.starts_with("oore ") || code.contains('\n') || code.contains('<') {
                    continue;
                }
                let Err(error) = command().try_get_matches_from(arguments(code)) else {
                    continue;
                };
                // Prose names a command without all it needs.
                let is_named = matches!(
                    error.kind(),
                    ErrorKind::MissingRequiredArgument
                        | ErrorKind::MissingSubcommand
                        | ErrorKind::InvalidValue
                        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                );
                assert!(is_named, "{}: `{code}`: {error}", guide.topic);
            }
        }
    }

    #[test]
    fn every_command_is_in_one_group() {
        let root = <crate::Cli as CommandFactory>::command();
        let mut shown: Vec<&str> = root
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .map(Command::get_name)
            .collect();
        let mut grouped: Vec<&str> = GROUPS
            .iter()
            .flat_map(|(_, names)| *names)
            .copied()
            .collect();
        shown.sort_unstable();
        grouped.sort_unstable();
        assert_eq!(shown, grouped);
    }

    #[test]
    fn help_points_to_guides_and_hides_the_environment() {
        let error = command()
            .try_get_matches_from(["oore", "signing", "add", "--help"])
            .unwrap_err();
        let help = error.to_string();
        assert!(help.contains("oore docs signing-android"), "{help}");
        assert!(help.contains("Connection and output:"), "{help}");
        assert!(!help.contains("OORE_TOKEN="), "{help}");
    }
}
