use std::fmt::Display;
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::api::{Api, OpError, Request};
use crate::{
    BoxFuture, app, approval, build, next, notes, pipeline, release, schema, tester, whoami,
};

/// What an operation may change, which decides who is offered it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Reads only.
    Read,
    /// Makes a link that lets anyone who has it download a build. Offered to
    /// everyone who can read the build, but not read-only.
    Link,
    /// Starts, stops or changes builds, notes and tester shares.
    Build,
    /// Pauses or halts a store release. Needs `release_operate`.
    ReleaseOperate,
    /// Raises, resumes, completes, approves or promotes. Needs
    /// `release_manage`.
    ReleaseManage,
}

/// The command that does the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// What follows `oore`, such as `build show`.
    Is(&'static str),
    /// There is none, and why. When a command written by hand does the same
    /// job, the reason starts with it, in backticks.
    None(&'static str),
}

impl Command {
    /// What a person in a terminal runs, such as `oore build show`, if there
    /// is anything.
    pub fn shell(&self) -> Option<String> {
        match self {
            Self::Is(command) => Some(format!("oore {command}")),
            Self::None(why) => {
                let (command, _) = why.strip_prefix("`oore ")?.split_once('`')?;
                Some(format!("oore {command}"))
            }
        }
    }
}

pub struct Meta {
    /// The MCP tool's name.
    pub tool: &'static str,
    pub command: Command,
    /// A few words, for tool lists.
    pub title: &'static str,
    /// What it does, for people and agents.
    pub about: &'static str,
    /// What only an agent needs to know: when to pick this tool, and what
    /// to call next. Empty when `about` says it all.
    pub for_agents: &'static str,
    /// Every API operation it may call, by operation ID. A test compares
    /// this with what it really calls.
    pub calls: &'static [&'static str],
    pub effect: Effect,
    /// Stops or throws away work, such as cancelling a build.
    pub destructive: bool,
    /// Calling it again with the same arguments changes nothing more.
    pub idempotent: bool,
}

/// What surrounds one run of an operation.
pub struct Cx<'a> {
    pub api: &'a dyn Api,
    /// The longest one call may take; `None` when it may take hours.
    pub longest_wait: Option<Duration>,
    /// How long to pause between checks when nothing says that something
    /// changed.
    pub poll: Duration,
    /// The repository the caller works in, such as `zerodha/kite`, to know
    /// which app is meant when none is named.
    pub here: Option<&'a str>,
    /// Hears of progress, as one line of JSON and as text.
    pub report: &'a (dyn Fn(&str, &str) -> Result<(), OpError> + Send + Sync),
}

impl Cx<'_> {
    pub fn report(&self, event: &(impl Serialize + Display)) -> Result<(), OpError> {
        let json = serde_json::to_string(event)
            .map_err(|error| OpError::new("internal", error.to_string()))?;
        (self.report)(&json, &event.to_string())
    }
}

/// How a run that worked can still be bad news, such as a build that
/// failed. The CLI exits with `exit`.
#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub exit: u8,
    pub code: &'static str,
    pub message: String,
}

/// One operation. `Self` is its arguments: the fields, with their doc
/// comments, types and defaults, are both the flags and the tool's input.
pub trait Op: clap::Args + DeserializeOwned + JsonSchema + Send + Sync + 'static {
    const META: Meta;
    /// The full answer, which `--json` prints.
    type Out: Serialize + Send + Sync;
    /// The answer an agent gets: what says what it is and what state it is
    /// in, since agents pay for every word they read. Empty options are left
    /// out of it.
    type View: Serialize + JsonSchema;

    fn run(&self, cx: &Cx<'_>) -> impl Future<Output = Result<Self::Out, OpError>> + Send;
    fn view(&self, out: Self::Out) -> Self::View;
    /// The answer a person reads.
    fn text(&self, out: &Self::Out) -> String;
    fn failure(&self, _out: &Self::Out) -> Option<Failure> {
        None
    }
}

/// What an operation that changes something is about to do.
pub struct Plan {
    /// Asks a person whether to go ahead.
    pub question: String,
    /// The call that makes the change. Its answer is the operation's.
    pub request: Request,
    /// What the plan looked up on the way, for a person who only wants to
    /// see it.
    pub state: Map<String, Value>,
}

/// An operation that can say what it would do before it does it.
pub trait Act: Op {
    /// Reads what it must know and changes nothing. With `preview`, also
    /// reads what tells a person whether it would work.
    fn plan(
        &self,
        cx: &Cx<'_>,
        preview: bool,
    ) -> impl Future<Output = Result<Plan, OpError>> + Send;
}

/// An operation with its types erased, as the MCP server uses it.
pub struct Entry {
    pub meta: Meta,
    pub input_schema: fn() -> Map<String, Value>,
    pub output_schema: fn() -> Map<String, Value>,
    /// The IDs of its command line arguments.
    pub arguments: fn() -> Vec<clap::Id>,
    /// Runs it with a tool call's arguments, and answers its `View`.
    pub call: Call,
}

type Call = for<'a> fn(Map<String, Value>, &'a Cx<'a>) -> BoxFuture<'a, Result<Value, OpError>>;

impl Entry {
    const fn of<T: Op>() -> Self {
        Self {
            meta: T::META,
            input_schema: schema::input::<T>,
            output_schema: schema::output::<T::View>,
            arguments: || {
                let command = T::augment_args(clap::Command::new(""));
                command
                    .get_arguments()
                    .map(|arg| arg.get_id().clone())
                    .collect()
            },
            call: |arguments, cx| Box::pin(call::<T>(arguments, cx)),
        }
    }
}

async fn call<T: Op>(mut arguments: Map<String, Value>, cx: &Cx<'_>) -> Result<Value, OpError> {
    // Clients send null for an optional argument they leave out.
    arguments.retain(|_, value| !value.is_null());
    let op: T = serde_json::from_value(Value::Object(arguments))
        .map_err(|error| OpError::new("invalid_arguments", error.to_string()))?;
    let out = op.run(cx).await?;
    let mut view = serde_json::to_value(op.view(out))
        .map_err(|error| OpError::new("internal", error.to_string()))?;
    schema::without_nulls(&mut view);
    Ok(view)
}

/// Every operation, in the order tool lists show them.
pub static REGISTRY: &[Entry] = &[
    Entry::of::<whoami::WhoAmI>(),
    Entry::of::<app::ListApps>(),
    Entry::of::<pipeline::ListPipelines>(),
    Entry::of::<pipeline::ListWorkflows>(),
    Entry::of::<pipeline::CheckPipelineFile>(),
    Entry::of::<pipeline::CheckStoreReadiness>(),
    Entry::of::<build::ListBuilds>(),
    Entry::of::<build::ShowBuild>(),
    Entry::of::<build::DiagnoseBuild>(),
    Entry::of::<next::NextSteps>(),
    Entry::of::<build::ReadBuildLog>(),
    Entry::of::<build::ListArtifacts>(),
    Entry::of::<build::GetInstallLinks>(),
    Entry::of::<build::RunBuild>(),
    Entry::of::<build::WaitForBuild>(),
    Entry::of::<build::CancelBuild>(),
    Entry::of::<build::RerunBuild>(),
    Entry::of::<build::RetryStep>(),
    Entry::of::<build::SendBuild>(),
    Entry::of::<notes::SetReleaseNotes>(),
    Entry::of::<tester::ListTesterGroups>(),
    Entry::of::<tester::ShareBuild>(),
    Entry::of::<release::ListReleases>(),
    Entry::of::<release::ShowRelease>(),
    Entry::of::<release::PauseRelease>(),
    Entry::of::<release::HaltRelease>(),
    Entry::of::<release::ResumeRelease>(),
    Entry::of::<release::RaiseRelease>(),
    Entry::of::<release::CompleteRelease>(),
    Entry::of::<release::ApproveRelease>(),
    Entry::of::<release::ReleaseNow>(),
    Entry::of::<release::RetryRelease>(),
    Entry::of::<release::PromoteBuild>(),
    Entry::of::<approval::GetApprovalRequest>(),
];

/// Fills in the names of operations in a hint: `name` turns the operation
/// that `[list_apps]` stands for into what the reader calls it.
pub fn name_operations(hint: &str, name: impl Fn(&Meta) -> String) -> String {
    fill_names(hint, |tool| find(tool).map(|entry| name(&entry.meta)))
}

/// Replaces each `[name]` that `fill` knows and leaves other brackets alone.
pub(crate) fn fill_names(text: &str, fill: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('[') {
        out.push_str(before);
        match after
            .split_once(']')
            .and_then(|(name, after)| Some((fill(name)?, after)))
        {
            Some((name, after)) => {
                out.push_str(&name);
                rest = after;
            }
            None => {
                out.push('[');
                rest = after;
            }
        }
    }
    out + rest
}

pub fn find(tool: &str) -> Option<&'static Entry> {
    REGISTRY.iter().find(|entry| entry.meta.tool == tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without `deny_unknown_fields` a misspelled argument is ignored, and
    /// the answer is about something the agent did not ask for.
    #[test]
    fn every_tool_refuses_unknown_arguments() {
        for entry in REGISTRY {
            assert_eq!(
                (entry.input_schema)().get("additionalProperties"),
                Some(&Value::Bool(false)),
                "{} needs #[serde(deny_unknown_fields)]",
                entry.meta.tool
            );
        }
    }

    #[test]
    fn hints_name_operations_for_their_reader() {
        let hint = "Use [get_build], not [that] or [";
        assert_eq!(
            name_operations(hint, |meta| meta.tool.to_uppercase()),
            "Use GET_BUILD, not [that] or ["
        );
    }

    #[test]
    fn every_argument_is_described() {
        for entry in REGISTRY {
            let schema = (entry.input_schema)();
            for (name, property) in schema["properties"].as_object().unwrap() {
                assert!(
                    property.get("description").is_some(),
                    "{} {name}",
                    entry.meta.tool
                );
            }
        }
    }
}
