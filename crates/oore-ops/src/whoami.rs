//! Who the caller is and what their token may do, so an agent can ask before
//! it runs into a refusal.

use oore_contract::{CurrentToken, TokenAbility, UserKind, UserProfileResponse};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::{OpError, Request};
use crate::text::time;
use crate::{Command, Cx, Effect, Meta, Op};

#[derive(Debug, clap::Args, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WhoAmI {}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WhoAmIView {
    pub name: Option<String>,
    pub email: String,
    /// The role calls run with.
    pub role: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[schemars(default)]
    pub service_account: bool,
    /// Left out when signed in without a token: the role decides then.
    pub token: Option<TokenView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TokenView {
    pub name: String,
    pub abilities: Vec<TokenAbility>,
    /// Calls that need these wait for a person's approval.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(default)]
    pub asks_first_for: Vec<TokenAbility>,
    /// The only apps it reaches. Left out for every app of its owner.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(default)]
    pub only_apps: Vec<String>,
    /// Unix time. Left out when it never expires.
    pub expires_at: Option<i64>,
}

fn role(out: &UserProfileResponse) -> &str {
    match &out.token {
        Some(token) => &token.role,
        None => &out.user.role,
    }
}

fn app_names(token: &CurrentToken) -> Vec<String> {
    token
        .apps
        .iter()
        .map(|app| app.name.as_ref().unwrap_or(&app.id).clone())
        .collect()
}

fn words(abilities: &[TokenAbility]) -> String {
    let names: Vec<&str> = abilities.iter().map(|ability| ability.as_str()).collect();
    names.join(", ")
}

impl Op for WhoAmI {
    const META: Meta = Meta {
        tool: "whoami",
        command: Command::Is("whoami"),
        title: "Who am I",
        about: "Show who you are signed in as and what your token may do.",
        for_agents: "Call it before a task that builds, releases or changes settings.",
        calls: &["get_me"],
        effect: Effect::Read,
        destructive: false,
        idempotent: true,
    };
    type Out = UserProfileResponse;
    type View = WhoAmIView;

    async fn run(&self, cx: &Cx<'_>) -> Result<UserProfileResponse, OpError> {
        cx.api
            .read(Request::get(&["v1", "users", "me"], "profile lookup"))
            .await
    }

    fn view(&self, out: UserProfileResponse) -> WhoAmIView {
        WhoAmIView {
            role: role(&out).to_string(),
            name: out.user.display_name,
            email: out.user.email,
            service_account: out.user.kind == UserKind::Service,
            token: out.token.map(|token| TokenView {
                only_apps: app_names(&token),
                name: token.name,
                // Over MCP, a token from before abilities reads and builds.
                abilities: token
                    .abilities
                    .into_iter()
                    .filter(|ability| {
                        token.abilities_chosen
                            || matches!(ability, TokenAbility::Read | TokenAbility::Build)
                    })
                    .collect(),
                asks_first_for: token.approval_abilities,
                expires_at: token.expires_at,
            }),
        }
    }

    fn text(&self, out: &UserProfileResponse) -> String {
        // A service account's address is made up, so its name says more.
        let who = match (&out.user.display_name, out.user.kind) {
            (Some(name), UserKind::Service) => format!("Service account {name}"),
            _ => out.user.email.clone(),
        };
        let mut text = format!("{who}, {}\n", role(out));
        let Some(token) = &out.token else {
            text.push_str(match out.signed_in_with {
                Some(_) => "Signed in without an API token: your role decides what you may do.\n",
                None => "This Oore is too old to say what an API token may do. Update it to see.\n",
            });
            return text;
        };
        text.push_str(&format!("Token:      {}\n", token.name));
        text.push_str(&format!("May:        {}\n", words(&token.abilities)));
        let reads_or_builds =
            |ability: &TokenAbility| matches!(ability, TokenAbility::Read | TokenAbility::Build);
        if !token.abilities_chosen && !token.abilities.iter().all(reads_or_builds) {
            text.push_str("            only read and build over MCP: nobody chose its abilities\n");
        }
        if !token.approval_abilities.is_empty() {
            let asks = words(&token.approval_abilities);
            text.push_str(&format!("Asks first: {asks}\n"));
        }
        let apps = match app_names(token) {
            names if names.is_empty() => "every app its owner reaches".to_string(),
            names => names.join(", "),
        };
        text.push_str(&format!("Apps:       {apps}\n"));
        let expires = token.expires_at.map_or("never".to_string(), time);
        text.push_str(&format!("Expires:    {expires}\n"));
        if token.mcp_only {
            text.push_str("Works only over MCP.\n");
        }
        text
    }
}
