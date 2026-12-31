//! `oore find` and `oore docs`: the way from what someone wants to do to the
//! command, API operation or guide for it.

use clap::{Args, Command};
use oore_ops::contract::{self, Operation};
use oore_ops::guides::{self, Guide};
use oore_ops::search::{self, Text};

use crate::cli_contract::{CliError, exit, print_json};

#[derive(Debug, Args)]
pub(crate) struct FindArgs {
    /// What you want to do or know, in your own words.
    #[arg(required = true, value_name = "WORDS")]
    question: Vec<String>,

    /// How many results to print.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(1..=50))]
    limit: u8,

    /// Print `[{"command", "summary"}]` as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct DocsArgs {
    /// The guide to read. Without it, the guides are listed.
    topic: Option<String>,

    /// Print the guide, or the list, as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct Found {
    pub(crate) command: String,
    summary: String,
}

/// Every command that does something, with what the search reads of it.
fn commands(command: &Command, path: &str, out: &mut Vec<(Found, Text)>) {
    let mut subcommands = command
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
        .peekable();
    if subcommands.peek().is_none() && !path.is_empty() {
        let summary = command
            .get_about()
            .map(ToString::to_string)
            .unwrap_or_default();
        let flags: Vec<String> = command
            .get_arguments()
            .filter(|arg| !arg.is_global_set() && arg.get_help_heading().is_none())
            .filter_map(|arg| arg.get_help().map(ToString::to_string))
            .collect();
        let text = Text::new(path, &summary, &flags.join(" "));
        let command = format!("oore {path}");
        out.push((Found { command, summary }, text));
        return;
    }
    for sub in subcommands {
        commands(sub, format!("{path} {}", sub.get_name()).trim(), out);
    }
}

/// The commands, operations and guides that fit, best first.
pub(crate) fn find(cli: &Command, question: &str, limit: usize) -> Vec<Found> {
    let mut entries = Vec::new();
    commands(cli, "", &mut entries);
    let commands = entries.len();
    for guide in guides::GUIDES.iter() {
        let found = Found {
            command: format!("oore docs {}", guide.topic),
            summary: format!("Guide: {}", guide.about),
        };
        let name = format!("{} {}", guide.topic, guide.title);
        entries.push((found, Text::new(&name, guide.about, guide.words)));
    }
    let operations = entries.len();
    for operation in contract::OPERATIONS.iter().filter(|o| !o.is_internal()) {
        let found = Found {
            command: format!("oore api {}", operation.id),
            summary: operation.summary.clone(),
        };
        let text = Text::new(
            &operation.id,
            &format!("{} {}", operation.area, operation.summary),
            &format!("{} {}", operation.about, operation.takes().join(" ")),
        );
        entries.push((found, text));
    }
    let (mut found, texts): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .map(|(found, text)| (Some(found), text))
        .unzip();
    let ranked = search::rank(question, &texts, |index| {
        // The exact name of a command or operation is what was meant.
        let exact = found[index]
            .as_ref()
            .is_some_and(|found| names_exactly(&found.command, question));
        let kind = match index {
            _ if index < commands => 1.0,
            _ if index < operations => search::GUIDE,
            // A command that does the same takes names and says more.
            _ => 0.7,
        };
        if exact { kind * 1e6 } else { kind }
    });
    ranked
        .into_iter()
        .take(limit)
        .filter_map(|index| found[index].take())
        .collect()
}

fn names_exactly(command: &str, question: &str) -> bool {
    let question = question.trim();
    let command = command.trim_start_matches("oore ");
    command == question.trim_start_matches("oore ")
        || command.strip_prefix("api ") == Some(question)
}

pub(crate) fn handle_find(args: FindArgs) -> anyhow::Result<()> {
    let question = args.question.join(" ");
    let found = find(&crate::help::command(), &question, args.limit.into());
    if args.json {
        return print_json(&found);
    }
    if found.is_empty() {
        println!("Nothing fits. Try other words, or list everything with `oore commands`.");
        return Ok(());
    }
    let width = found.iter().map(|f| f.command.len()).max().unwrap_or(0);
    for found in &found {
        println!(
            "{:<width$}  {}",
            found.command,
            first_sentence(&found.summary)
        );
    }
    println!(
        "\nAdd --help to a command to see how it is used, or --describe to `oore api <name>`."
    );
    Ok(())
}

fn first_sentence(text: &str) -> &str {
    text.split_once(". ").map_or(text, |(first, _)| first)
}

/// The guide with every operation named as a command.
pub(crate) fn guide_text(guide: &Guide) -> String {
    let api = |operation: &Operation| format!("oore api {}", operation.id);
    guide.text(
        |meta| {
            meta.command
                .shell()
                .unwrap_or_else(|| meta.title.to_lowercase())
        },
        api,
    )
}

pub(crate) fn handle_docs(args: DocsArgs) -> anyhow::Result<()> {
    let Some(topic) = args.topic.as_deref().map(str::trim) else {
        if args.json {
            let guides: Vec<_> = guides::GUIDES
                .iter()
                .map(|guide| serde_json::json!({"topic": guide.topic, "title": guide.title, "about": guide.about}))
                .collect();
            return print_json(&guides);
        }
        for guide in guides::GUIDES.iter() {
            println!("{:<16} {}", guide.topic, guide.about);
        }
        println!(
            "\nRead one with `oore docs <topic>`. The full docs are at https://docs.oore.build."
        );
        return Ok(());
    };
    let guide = guides::find(topic).ok_or_else(|| {
        let found = find(&crate::help::command(), topic, 50);
        let close: Vec<&str> = found
            .iter()
            .filter_map(|found| found.command.strip_prefix("oore docs "))
            .take(3)
            .collect();
        CliError::new(
            exit::NOT_FOUND,
            "not_found",
            format!("there is no guide '{topic}'"),
        )
        .with_hint(if close.is_empty() {
            "List them with `oore docs`.".to_string()
        } else {
            format!(
                "Did you mean {}? `oore docs` lists them all.",
                close.join(", ")
            )
        })
    })?;
    let text = guide_text(guide);
    if args.json {
        return print_json(&serde_json::json!({
            "topic": guide.topic, "title": guide.title, "about": guide.about, "text": text,
        }));
    }
    print!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `oore docs signing-android` said "Check with `check a pipeline file`".
    #[test]
    fn guides_name_commands_a_terminal_has() {
        for guide in guides::GUIDES.iter() {
            guide.text(
                |meta| {
                    let command = meta.command.shell();
                    assert!(command.is_some(), "{}: {}", guide.topic, meta.tool);
                    command.unwrap_or_default()
                },
                |api| api.id.clone(),
            );
        }
        let guide = guides::find("signing-android").expect("the guide");
        assert!(guide_text(guide).contains("Check with `oore pipeline validate`"));
    }

    #[test]
    fn plain_words_find_the_command() {
        let cli = crate::help::command();
        let mut missed = Vec::new();
        for (question, expected) in [
            ("what should I do next", "oore next"),
            ("add an app", "oore app add"),
            ("connect google play", "oore store connect"),
            ("testflight", "oore docs store-app-store"),
            ("firebase crashes", "oore docs store-firebase"),
            ("invite a teammate", "oore docs people"),
            ("invite a teammate", "oore api invite_user"),
            ("why did my build fail", "oore build why"),
            ("add a keystore", "oore signing add"),
            ("sign ios app", "oore docs signing-ios"),
            ("add an environment variable", "oore secret set"),
            ("set a password for a build", "oore secret set"),
            (
                "connect google play",
                "oore api update_project_google_play_connection",
            ),
            ("add an app", "oore docs add-app"),
            ("create a pipeline", "oore api create_pipeline"),
            ("who deleted the pipeline", "oore api list_audit_logs"),
            ("notify slack", "oore docs notifications"),
            ("stop a rollout", "oore release halt"),
            ("give testers a build", "oore docs testers"),
            ("send a build to testers", "oore build share"),
            ("download the apk", "oore artifact download"),
            ("nightly builds", "oore docs pipeline-file"),
            ("move from codemagic", "oore docs switch-ci"),
            ("run a build", "oore build run"),
            ("restart a build", "oore build rerun"),
            ("publish to production", "oore docs releases"),
            ("raise the rollout to 50 percent", "oore release raise"),
            ("is a runner online", "oore runner list"),
            ("make a token for my agent", "oore token create"),
            ("crash rate", "oore api get_store_vitals"),
            ("back up oore", "oore backup create"),
            ("list_builds", "oore api list_builds"),
        ] {
            let found = find(&cli, question, 5);
            let names: Vec<&str> = found.iter().map(|f| f.command.as_str()).collect();
            if !names.contains(&expected) {
                missed.push(format!("{question}: {expected} not in {names:#?}"));
            }
        }
        assert!(missed.is_empty(), "{}", missed.join("\n"));
        assert!(find(&cli, "zzzz", 5).is_empty());
    }
}
