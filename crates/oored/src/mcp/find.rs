//! `find` and `read_guide`: how an agent learns what Oore can do. One search
//! covers the tools, everything `read_data` and `change_data` reach, what
//! only a person or the CLI can do, and the guides.

use std::sync::LazyLock;

use oore_ops::contract::{self, OPERATIONS, Operation};
use oore_ops::guides::{self, Guide};
use oore_ops::search::{self, Text};
use oore_ops::{Effect, Entry, REGISTRY};
use serde_json::{Value, json};

use super::answer::ToolError;
use super::data;
use super::exposure::{self, Exposure};

/// What the caller may do, so a result says when their token is not enough.
#[derive(Clone, Copy)]
pub struct Allowed<'a> {
    pub tool: &'a (dyn Fn(Effect) -> bool + Sync),
    pub read_admin: bool,
    /// The caller's role.
    pub role: &'a str,
    pub change: bool,
}

enum Item {
    Tool(&'static Entry),
    Operation(&'static Operation, Exposure),
    Guide(&'static Guide),
}

/// Everything there is to find, and what the search reads of it.
static INDEX: LazyLock<(Vec<Item>, Vec<Text>)> = LazyLock::new(|| {
    let tools = REGISTRY.iter().map(|entry| {
        let meta = &entry.meta;
        let about = format!("{} {}", meta.title, meta.about);
        let schema = Value::Object((entry.input_schema)());
        let text = Text::new(
            meta.tool,
            &about,
            &format!("{} {}", meta.for_agents, field_names(&schema)),
        );
        (Item::Tool(entry), text)
    });
    let guides = guides::GUIDES.iter().map(|guide| {
        let name = format!("{} {}", guide.topic, guide.title);
        let text = Text::new(&name, guide.about, guide.words);
        (Item::Guide(guide), text)
    });
    let operations = OPERATIONS
        .iter()
        .filter(|operation| !operation.is_internal())
        .filter_map(|operation| Some((operation, exposure::of(&operation.id)?)))
        // A tool stands for its operation, and a read that is not for agents
        // is a page or a file, never an answer.
        .filter(|(operation, exposure)| match exposure {
            Exposure::Tool(_) => false,
            Exposure::Never(_) => operation.method != "GET",
            _ => true,
        })
        .map(|(operation, exposure)| {
            let about = format!("{} {}", operation.area, operation.summary);
            let more = format!(
                "{} {} {}",
                operation.about,
                operation.takes().join(" "),
                operation.returns.join(" ")
            );
            let text = Text::new(&operation.id, &about, &more);
            (Item::Operation(operation, exposure), text)
        });
    tools.chain(guides).chain(operations).unzip()
});

fn field_names(schema: &Value) -> String {
    schema["properties"]
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.keys())
        .fold(String::new(), |all, name| all + " " + name)
}

pub fn find(question: &str, limit: usize, allowed: Allowed<'_>) -> Value {
    let question = question.trim();
    if let Some(found) = by_name(question, allowed) {
        return json!({"found": [found]});
    }
    let (items, texts) = &*INDEX;
    let weight = |index: usize| match &items[index] {
        Item::Guide(_) => search::GUIDE,
        _ => 1.0,
    };
    let found: Vec<Value> = search::rank(question, texts, weight)
        .into_iter()
        .take(limit)
        .map(|index| describe(&items[index], allowed))
        .collect();
    let next = if found.is_empty() {
        "Nothing fits. Try other words. \"everything\" lists every operation by name."
    } else {
        "Call it as \"use\" says; find its exact name to see every field. What is not over MCP a person does in the web app or in a terminal."
    };
    json!({"found": found, "next": next})
}

/// The whole description of what has exactly this name.
fn by_name(name: &str, allowed: Allowed<'_>) -> Option<Value> {
    if name.eq_ignore_ascii_case("everything") {
        return Some(everything());
    }
    if let Some(entry) = oore_ops::find(name) {
        return Some(describe(&Item::Tool(entry), allowed));
    }
    if let Some(operation) = contract::operation(name) {
        let exposure = exposure::of(name)?;
        if let Exposure::Tool(tool) = exposure {
            return Some(describe(&Item::Tool(oore_ops::find(tool)?), allowed));
        }
        let mut out = describe(&Item::Operation(operation, exposure), allowed);
        if matches!(exposure, Exposure::Never(_)) {
            return Some(out);
        }
        let whole = operation.describe();
        for key in [
            "about",
            "parameters",
            "required",
            "body",
            "takes_idempotency_key",
            "returns",
        ] {
            if let Some(value) = whole.get(key) {
                out[key] = value.clone();
            }
        }
        if let Some(out) = out.as_object_mut() {
            out.remove("takes");
        }
        return Some(out);
    }
    // A description of a large body names its inner objects.
    if name.contains(char::is_uppercase) {
        return contract::schema(name).map(|schema| json!({"schema": name, "fields": schema}));
    }
    None
}

/// Every operation by area, for when words do not lead there.
fn everything() -> Value {
    let mut areas = serde_json::Map::new();
    for item in &INDEX.0 {
        if let Item::Operation(operation, _) = item {
            let names = areas.entry(&operation.area).or_insert_with(|| json!([]));
            if let Some(names) = names.as_array_mut() {
                names.push(json!(operation.id));
            }
        }
    }
    json!({"operations": areas})
}

fn describe(item: &Item, allowed: Allowed<'_>) -> Value {
    match item {
        Item::Tool(entry) => {
            let meta = &entry.meta;
            let mut out = json!({"use": meta.tool, "what": meta.about});
            if !(allowed.tool)(meta.effect) {
                out["needs"] = json!(match meta.effect {
                    Effect::ReleaseOperate => "a token with the release_operate ability",
                    Effect::ReleaseManage => "a token with the release_manage ability",
                    _ => "a token with the build ability",
                });
                // Not in the tool list this caller gets.
                out["not_in_your_tools"] = json!(true);
            }
            out
        }
        Item::Guide(guide) => {
            json!({"use": "read_guide", "topic": guide.topic, "what": guide.about})
        }
        Item::Operation(operation, exposure) => {
            let mut out = json!({"operation": operation.id, "what": operation.summary});
            match exposure {
                Exposure::Never(reason) => {
                    out["not_over_mcp"] = json!(reason);
                    out["for_a_person"] = json!(format!("oore api {}", operation.id));
                    return out;
                }
                Exposure::Change => {
                    out["use"] = json!("change_data");
                    if !allowed.change {
                        out["needs"] = json!(data::CHANGE_NEEDS);
                    }
                }
                _ => {
                    out["use"] = json!("read_data");
                    if *exposure == Exposure::AdminRead && !allowed.read_admin {
                        out["needs"] = json!("a token with the read_admin ability");
                    }
                }
            }
            out["takes"] = json!(operation.takes());
            out
        }
    }
}

/// A guide with every operation named the way this agent calls it.
pub fn read_guide(topic: &str) -> Result<Value, ToolError> {
    let guide = guides::find(topic.trim()).ok_or_else(|| {
        let topics: Vec<&str> = guides::GUIDES.iter().map(|guide| guide.topic).collect();
        ToolError::usage(format!(
            "There is no guide {topic:?}. There are: {}.",
            topics.join(", ")
        ))
    })?;
    Ok(json!({"topic": guide.topic, "text": guide_text(guide)}))
}

pub fn guide_text(guide: &Guide) -> String {
    guide.text(
        |meta| meta.tool.to_string(),
        |operation| match exposure::of(&operation.id) {
            Some(Exposure::Tool(tool)) => tool.to_string(),
            Some(Exposure::Change) => format!("change_data {}", operation.id),
            Some(Exposure::Never(_)) | None => format!("oore api {}", operation.id),
            _ => format!("read_data {}", operation.id),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Allowed<'static> = Allowed {
        tool: &|_| true,
        read_admin: true,
        role: "owner",
        change: true,
    };

    fn name(found: &Value) -> String {
        for key in ["operation", "topic", "use"] {
            if let Some(name) = found[key].as_str() {
                return name.to_string();
            }
        }
        String::new()
    }

    fn names(question: &str, limit: usize) -> Vec<String> {
        let found = find(question, limit, ALL);
        found["found"]
            .as_array()
            .unwrap()
            .iter()
            .map(name)
            .collect()
    }

    #[test]
    fn plain_words_find_what_does_it() {
        let mut missed = Vec::new();
        for (question, expected) in [
            ("what should I do next", "next_steps"),
            ("connect google play", "store-google-play"),
            // Reads.
            ("audit log", "list_audit_logs"),
            ("all users and their roles", "list_users"),
            ("build success rate trends", "get_build_trends"),
            ("app size report of a build", "get_build_size_report"),
            ("members of a project", "list_project_members"),
            ("runners online", "list_runners"),
            ("tester feedback recent", "list_recent_feedback"),
            ("store crash vitals", "get_store_vitals"),
            ("crash rate in the store", "get_store_vitals"),
            ("release freezes", "list_release_freezes"),
            ("notification channels", "list_notification_channels"),
            ("which API tokens exist", "list_api_tokens"),
            ("failed tests of a build", "get_build_test_results"),
            ("retention policy", "get_retention_policy"),
            ("average build duration over time", "get_build_trends"),
            ("runner disk space", "get_runner"),
            ("who installed this build", "list_build_installs"),
            (
                "what secrets does the pipeline have",
                "list_pipeline_secrets",
            ),
            (
                "when does the iOS certificate expire",
                "list_expiring_signing",
            ),
            ("android keystore", "list_signing_identities"),
            (
                "is an update of Oore available",
                "get_runtime_update_status",
            ),
            ("connected GitHub repositories", "list_repositories"),
            ("release notes of a version", "get_release_notes"),
            ("environments of an app", "list_project_environments"),
            ("AI settings", "get_ai_settings"),
            ("my inbox", "get_inbox"),
            ("open incidents", "list_operator_incidents"),
            (
                "the settings of a pipeline",
                "list_pipeline_workflow_settings",
            ),
            // Tools.
            ("list builds", "list_builds"),
            ("why did the build fail", "diagnose_build"),
            ("stop a build", "cancel_build"),
            ("widen the rollout", "update_rollout"),
            // Changes.
            ("add an app", "create_project"),
            ("create a pipeline", "create_pipeline"),
            ("rename a runner", "update_runner"),
            (
                "connect google play",
                "update_project_google_play_connection",
            ),
            ("freeze releases", "set_release_freeze"),
            ("create a tester group", "create_tester_group"),
            // What only a person does, and guides.
            ("invite a teammate", "invite_user"),
            ("invite a teammate", "people"),
            ("add a secret", "create_project_secret"),
            ("add a secret", "secrets"),
            ("how do I sign ios", "signing-ios"),
            ("send notifications to slack", "notifications"),
            ("write .oore.yaml", "pipeline-file"),
            ("move from bitrise", "switch-ci"),
        ] {
            let names = names(question, 5);
            if !names.iter().any(|name| name == expected) {
                missed.push(format!("{question}: {expected} not in {names:?}"));
            }
        }
        assert!(missed.is_empty(), "{}", missed.join("\n"));
        assert_eq!(find("zzzz", 5, ALL)["found"], json!([]));
    }

    #[test]
    fn an_exact_name_shows_every_field() {
        for operation in OPERATIONS.iter() {
            let found = find(&operation.id, 5, ALL);
            assert!(found["found"][0].is_object(), "{}", operation.id);
        }
        let found = find("create_project", 5, ALL);
        let create = &found["found"][0];
        assert_eq!(create["use"], "change_data");
        assert_eq!(create["body"]["properties"]["name"]["type"], "string");
        assert_eq!(create["body"]["required"], json!(["name"]));

        let inner = find("PipelineExecutionConfig", 5, ALL);
        assert!(inner["found"][0]["fields"]["properties"].is_object());

        let all = find("everything", 5, ALL);
        let releases = all["found"][0]["operations"]["Releases"]
            .as_array()
            .unwrap();
        assert!(releases.contains(&json!("get_release")));
    }

    #[test]
    fn a_result_says_what_the_token_lacks() {
        let little = Allowed {
            tool: &|effect| effect == Effect::Read,
            read_admin: false,
            role: "owner",
            change: false,
        };
        let needs = |name: &str| find(name, 1, little)["found"][0]["needs"].clone();
        assert_eq!(needs("list_users"), "a token with the read_admin ability");
        assert_eq!(
            needs("release_now"),
            "a token with the release_manage ability"
        );
        assert_eq!(needs("create_project"), data::CHANGE_NEEDS);
        assert_eq!(needs("get_project"), Value::Null);
        let person = &find("invite_user", 1, little)["found"][0];
        assert_eq!(person["for_a_person"], "oore api invite_user");
    }

    #[test]
    fn guides_use_the_names_of_tools() {
        let text = read_guide("first-build").unwrap()["text"].to_string();
        assert!(text.contains("`run_build`"), "{text}");
        assert!(text.contains("`read_data list_runners`"), "{text}");
        let error = read_guide("nope").unwrap_err();
        assert!(error.message.contains("signing-ios"));
        // Every tool is found by its own name.
        for tool in REGISTRY.iter().map(|entry| entry.meta.tool) {
            assert_eq!(find(tool, 1, ALL)["found"][0]["use"], tool);
        }
    }
}
