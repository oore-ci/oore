//! Tester groups, and sending a build to one.

use oore_contract::{BuildShare, ListTesterGroupsResponse, SendBuildToGroupRequest, TesterGroup};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::{Api, OpError, Request};
use crate::app::same_name;
use crate::args::Id;
use crate::text::{filled, render_table};
use crate::{Command, Cx, Effect, Meta, Op, build};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTesterGroups {}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TesterGroupsView {
    pub groups: Vec<TesterGroupView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TesterGroupView {
    pub id: String,
    pub name: String,
    pub member_count: usize,
}

impl Op for ListTesterGroups {
    const META: Meta = Meta {
        tool: "list_tester_groups",
        command: Command::Is("tester group list"),
        title: "List tester groups",
        about: "List tester groups and their members.",
        for_agents: "Answers how many members each has.",
        calls: &["list_tester_groups"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = ListTesterGroupsResponse;
    type View = TesterGroupsView;

    async fn run(&self, cx: &Cx<'_>) -> Result<Self::Out, OpError> {
        list(cx.api).await
    }

    fn view(&self, out: Self::Out) -> TesterGroupsView {
        TesterGroupsView {
            groups: out
                .groups
                .into_iter()
                .map(|group| TesterGroupView {
                    id: group.id,
                    name: group.name,
                    member_count: group.members.len(),
                })
                .collect(),
        }
    }

    fn text(&self, out: &Self::Out) -> String {
        if out.groups.is_empty() {
            return "No tester groups. Create one with `oore tester group create --name <name>`.\n"
                .into();
        }
        let rows: Vec<Vec<String>> = out
            .groups
            .iter()
            .map(|group| {
                vec![
                    group.id.clone(),
                    group.name.clone(),
                    group.members.len().to_string(),
                    first_members(group),
                ]
            })
            .collect();
        render_table(&["ID", "GROUP", "PEOPLE", "MEMBERS"], &rows)
    }
}

/// The first few members, and how many more there are. `--json` has them all.
fn first_members(group: &TesterGroup) -> String {
    const SHOWN: usize = 3;
    let members: Vec<&str> = group.members.iter().map(|m| m.email.as_str()).collect();
    match members.len().saturating_sub(SHOWN) {
        0 => members.join(", "),
        more => format!("{} and {more} more", members[..SHOWN].join(", ")),
    }
}

/// A group and its members, on one line.
pub fn describe(group: &TesterGroup) -> String {
    let members: Vec<&str> = group.members.iter().map(|m| m.email.as_str()).collect();
    let members = match members.is_empty() {
        true => "no members".to_string(),
        false => members.join(", "),
    };
    format!("{} ({}): {members}\n", group.name, group.id)
}

async fn list(api: &dyn Api) -> Result<ListTesterGroupsResponse, OpError> {
    let path = ["v1", "tester-groups"];
    api.read(Request::get(&path, "tester group list")).await
}

/// The group with this ID, or else with this name.
pub async fn resolve(api: &dyn Api, value: &str) -> Result<TesterGroup, OpError> {
    find(list(api).await?.groups, value)
}

fn find(mut groups: Vec<TesterGroup>, value: &str) -> Result<TesterGroup, OpError> {
    let value = value.trim();
    let at = groups
        .iter()
        .position(|group| group.id == value)
        .or_else(|| {
            groups
                .iter()
                .position(|group| same_name(&group.name, value))
        });
    if let Some(at) = at {
        return Ok(groups.swap_remove(at));
    }
    let error = OpError::not_found(format!("no tester group has the ID or name '{value}'"));
    let names: Vec<&str> = groups.iter().map(|group| group.name.as_str()).collect();
    Err(match names.is_empty() {
        true => error,
        false => error.with_hint(format!("Groups: {}", names.join(", "))),
    })
}

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShareBuild {
    /// The build to send: its ID, number (12 or Kite#12) or latest.
    #[arg(value_name = "BUILD")]
    pub build_id: Id,

    /// Tester group to send it to, by name or ID.
    #[arg(long)]
    pub group: Id,

    /// A note for the testers, added to the email.
    #[arg(long)]
    pub message: Option<String>,

    /// Send the same key when retrying, so it runs once.
    #[arg(long, value_name = "KEY")]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ShareView {
    pub id: String,
    pub group_name: String,
    pub sent_at: i64,
    pub recipients: usize,
    /// People who cannot open this app, so they got no install link.
    pub without_access: Vec<String>,
}

fn without_access(share: &BuildShare) -> Vec<String> {
    share
        .recipients
        .iter()
        .filter(|recipient| recipient.no_access)
        .map(|recipient| recipient.email.clone())
        .collect()
}

impl Op for ShareBuild {
    const META: Meta = Meta {
        tool: "share_build_with_testers",
        command: Command::Is("build share"),
        title: "Send a build to testers",
        about: "Send a build to a tester group by email.",
        for_agents: "Each member gets an install link.",
        calls: build::calls_to_find_a_build!["list_tester_groups", "send_build_to_group"],
        effect: Effect::Build,
        destructive: false,
        idempotent: false,
    };
    type Out = BuildShare;
    type View = ShareView;

    async fn run(&self, cx: &Cx<'_>) -> Result<BuildShare, OpError> {
        let group = resolve(cx.api, self.group.as_str()).await?;
        let path = [
            "v1",
            "builds",
            &build::resolve(cx, &self.build_id).await?,
            "shares",
        ];
        let request = Request::post(&path, "build share")
            .body(&SendBuildToGroupRequest {
                group_id: group.id,
                message: filled(self.message.as_deref()).map(str::to_string),
            })
            .once(self.idempotency_key.as_deref());
        cx.api.read(request).await
    }

    fn view(&self, out: BuildShare) -> ShareView {
        ShareView {
            without_access: without_access(&out),
            id: out.id,
            group_name: out.group_name,
            sent_at: out.sent_at,
            recipients: out.recipients.len(),
        }
    }

    fn text(&self, out: &BuildShare) -> String {
        let mut text = format!(
            "Sent build {} to {} ({} people).\n",
            out.build_id,
            out.group_name,
            out.recipients.len()
        );
        let without_access = without_access(out);
        if !without_access.is_empty() {
            text.push_str(&format!(
                "These people cannot open this app, so their email has no install link: {}\n",
                without_access.join(", ")
            ));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_is_found_by_id_or_name() {
        let groups = || {
            [("g1", "QA"), ("g2", "Leadership")]
                .map(|(id, name)| TesterGroup {
                    id: id.into(),
                    name: name.into(),
                    members: Vec::new(),
                    created_at: 0,
                    updated_at: 0,
                })
                .to_vec()
        };
        assert_eq!(find(groups(), "g2").unwrap().name, "Leadership");
        assert_eq!(find(groups(), "qa").unwrap().id, "g1");
        let missing = find(groups(), "Design").unwrap_err();
        assert_eq!(missing.code, "not_found");
        assert_eq!(missing.hint.unwrap(), "Groups: QA, Leadership");
    }
}
