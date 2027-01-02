//! Calls that wait for a person's approval ("ask a person first").

use oore_contract::{ApprovalRequest, ApprovalRequestResult, ApprovalRequestStatus};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::{OpError, Request};
use crate::args::Id;
use crate::{Command, Cx, Effect, Meta, Op};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetApprovalRequest {
    /// The ID a tool returned while waiting for approval.
    pub approval_request_id: Id,
}

/// What an agent is told about its own request. Who asked is not repeated.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ApprovalView {
    pub id: String,
    pub status: ApprovalRequestStatus,
    pub summary: String,
    /// Where a person answers it.
    pub url: Option<String>,
    pub expires_at: i64,
    pub decided_by_email: Option<String>,
    pub result: Option<ApprovalRequestResult>,
}

impl From<ApprovalRequest> for ApprovalView {
    fn from(request: ApprovalRequest) -> Self {
        Self {
            id: request.id,
            status: request.status,
            summary: request.summary,
            url: request.url,
            expires_at: request.expires_at,
            decided_by_email: request.decided_by_email,
            result: request.result,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AnsweredApprovalView {
    #[serde(flatten)]
    pub request: ApprovalView,
    pub next: &'static str,
}

fn next(status: ApprovalRequestStatus) -> &'static str {
    match status {
        ApprovalRequestStatus::Pending => {
            "Still waiting for a person. Ask again in a minute or two."
        }
        ApprovalRequestStatus::Running => "Approved and running now. Ask again in a few seconds.",
        ApprovalRequestStatus::Approved => "Approved. result holds the call's answer.",
        ApprovalRequestStatus::Failed => "Approved, but the call could not run. result says why.",
        ApprovalRequestStatus::Denied => {
            "A person said no. Do not send the call again unless asked."
        }
        ApprovalRequestStatus::Expired => {
            "Nobody answered in time. Send the call again to ask again."
        }
    }
}

impl Op for GetApprovalRequest {
    const META: Meta = Meta {
        tool: "get_approval_request",
        command: Command::None("a command waits for the answer itself with `--wait`"),
        title: "Get an approval request",
        about: "Check whether a call waiting for a person's approval was approved, denied, or \
                expired, and once approved, return the call's answer.",
        for_agents: "",
        calls: &["get_approval_request"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = ApprovalRequest;
    type View = AnsweredApprovalView;

    async fn run(&self, cx: &Cx<'_>) -> Result<ApprovalRequest, OpError> {
        let path = ["v1", "approval-requests", self.approval_request_id.as_str()];
        cx.api.read(Request::get(&path, "approval request")).await
    }

    fn view(&self, out: ApprovalRequest) -> AnsweredApprovalView {
        AnsweredApprovalView {
            next: next(out.status),
            request: out.into(),
        }
    }

    fn text(&self, out: &ApprovalRequest) -> String {
        format!("{}: {}\n", out.summary, next(out.status))
    }
}
