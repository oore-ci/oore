//! `oore user …` and `oore app member …`: who has an account on this Oore, and
//! who can open an app.

use clap::{Args, Subcommand, ValueEnum};
use oore_contract::{
    AddProjectMemberResponse, CreateServiceAccountResponse, InviteUserResponse, ListUsersResponse,
    ProjectMember, ProjectMemberCandidate, UpdateProjectMemberResponse, UpdateUserRoleResponse,
    User,
};
use reqwest::Method;
use serde_json::{Value, json};

use crate::admin_api::{api_url, call, confirm, decode, get, get_all, print_json, print_table};
use crate::approval_wait::wait_for_approval;
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, exit};

#[derive(Debug, Args)]
pub(crate) struct UserArgs {
    #[command(subcommand)]
    command: UserSubcommand,
}

#[derive(Debug, Subcommand)]
enum UserSubcommand {
    /// List the people and service accounts on this Oore.
    List(UserListArgs),
    /// Give someone an account, and the apps they work on. Oore sends no email.
    Invite(InviteArgs),
    /// Create a service account: it cannot sign in, and acts through API
    /// tokens.
    CreateServiceAccount(CreateServiceAccountArgs),
    /// Change what a user may do on this Oore.
    SetRole(UserSetRoleArgs),
    /// Stop a user's access at once. Ends their sessions and revokes their
    /// API tokens.
    Disable(DisableArgs),
    /// Let a disabled user back in. Revoked API tokens stay revoked.
    Enable(EnableArgs),
}

/// The roles a user can be given. There is one owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AccountRole {
    /// Manages settings, people and every app. Only the owner can give it.
    Admin,
    /// Builds and changes the apps they are added to.
    Developer,
    /// A tester: installs builds of the apps they are added to.
    QaViewer,
}

impl AccountRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Developer => "developer",
            Self::QaViewer => "qa_viewer",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AppRole {
    /// Also manages the app's settings and members.
    Maintainer,
    /// Runs builds and changes pipelines.
    Developer,
    /// Reads and installs builds. The only one a tester (`qa-viewer`) can have.
    Viewer,
}

impl AppRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::Maintainer => "maintainer",
            Self::Developer => "developer",
            Self::Viewer => "viewer",
        }
    }

    /// What someone with this account role joins an app as.
    fn usual_for(account_role: &str) -> Self {
        if account_role == "qa_viewer" {
            Self::Viewer
        } else {
            Self::Developer
        }
    }
}

#[derive(Debug, Args)]
struct UserListArgs {
    /// Only users whose email, name, role or status has this text.
    #[arg(long, value_name = "TEXT")]
    search: Option<String>,

    /// Only service accounts.
    #[arg(long)]
    service_accounts: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct InviteArgs {
    /// The email they will sign in with.
    email: String,

    /// What they may do on this Oore.
    #[arg(long, value_enum)]
    role: AccountRole,

    /// An app to add them to, by name or ID. Repeat for several. A developer
    /// joins as developer, a tester as viewer.
    #[arg(long = "app", alias = "project", value_name = "APP")]
    apps: Vec<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// If a person must approve this first, wait for the answer.
    #[arg(long)]
    wait: bool,

    /// Print the user and their app memberships as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct CreateServiceAccountArgs {
    /// A name that says what it is for, such as "deploy-bot".
    name: String,

    /// What it may do on this Oore.
    #[arg(long, value_enum)]
    role: AccountRole,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// If a person must approve this first, wait for the answer.
    #[arg(long)]
    wait: bool,

    /// Print the account as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct UserSetRoleArgs {
    /// The user, by email or ID, or a service account by name.
    user: String,

    /// The new role.
    #[arg(value_enum)]
    role: AccountRole,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// If a person must approve this first, wait for the answer.
    #[arg(long)]
    wait: bool,

    /// Print the user as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DisableArgs {
    /// The user, by email or ID, or a service account by name.
    user: String,

    /// Disable without asking. Required when no terminal is attached.
    #[arg(long, short = 'y')]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// If a person must approve this first, wait for the answer.
    #[arg(long)]
    wait: bool,

    /// Print `{"disabled": true}` as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct EnableArgs {
    /// The user, by email or ID, or a service account by name.
    user: String,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// If a person must approve this first, wait for the answer.
    #[arg(long)]
    wait: bool,

    /// Print the user as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct MemberArgs {
    #[command(subcommand)]
    command: MemberSubcommand,
}

#[derive(Debug, Subcommand)]
enum MemberSubcommand {
    /// List who was added to an app. Owners and admins open every app and are
    /// not listed.
    List(MemberListArgs),
    /// Add someone who has an account to an app.
    Add(MemberAddArgs),
    /// Change what a member may do in an app.
    SetRole(MemberSetRoleArgs),
    /// Take an app away from a member. Their account stays.
    Remove(MemberRemoveArgs),
}

#[derive(Debug, Args)]
struct MemberListArgs {
    /// The app, by name or ID. Defaults to the app of the repository this
    /// runs in.
    #[arg(long, alias = "project")]
    app: Option<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the daemon's response as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct MemberAddArgs {
    /// The user, by email or ID, or a service account by name.
    user: String,

    /// The app, by name or ID.
    #[arg(long, alias = "project")]
    app: String,

    /// What they may do in the app. Without it a developer joins as
    /// developer and a tester as viewer.
    #[arg(long, value_enum)]
    role: Option<AppRole>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// If a person must approve this first, wait for the answer.
    #[arg(long)]
    wait: bool,

    /// Print the membership as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct MemberSetRoleArgs {
    /// The member, by email or ID, or a service account by name.
    user: String,

    /// The new role.
    #[arg(value_enum)]
    role: AppRole,

    /// The app, by name or ID.
    #[arg(long, alias = "project")]
    app: String,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// If a person must approve this first, wait for the answer.
    #[arg(long)]
    wait: bool,

    /// Print the membership as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct MemberRemoveArgs {
    /// The member, by email or ID, or a service account by name.
    user: String,

    /// The app, by name or ID.
    #[arg(long, alias = "project")]
    app: String,

    /// Remove without asking. Required when no terminal is attached.
    #[arg(long, short = 'y')]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// If a person must approve this first, wait for the answer.
    #[arg(long)]
    wait: bool,

    /// Print `{"removed": true}` as JSON.
    #[arg(long)]
    json: bool,
}

pub(crate) async fn handle_user(args: UserArgs) -> anyhow::Result<()> {
    match args.command {
        UserSubcommand::List(args) => list_users(args).await,
        UserSubcommand::Invite(args) => invite(args).await,
        UserSubcommand::CreateServiceAccount(args) => create_service_account(args).await,
        UserSubcommand::SetRole(args) => set_user_role(args).await,
        UserSubcommand::Disable(args) => disable(args).await,
        UserSubcommand::Enable(args) => enable(args).await,
    }
}

pub(crate) async fn handle_member(args: MemberArgs) -> anyhow::Result<()> {
    match args.command {
        MemberSubcommand::List(args) => list_members(args).await,
        MemberSubcommand::Add(args) => add_member(args).await,
        MemberSubcommand::SetRole(args) => set_member_role(args).await,
        MemberSubcommand::Remove(args) => remove_member(args).await,
    }
}

/// Someone a command can name: by ID, by email, or by name for a service
/// account, whose email is a placeholder.
trait Named {
    fn user_id(&self) -> &str;
    fn email(&self) -> &str;
    fn name(&self) -> Option<&str>;

    fn is_service_account(&self) -> bool {
        self.email().starts_with("service-account+") && self.email().ends_with("@oore.invalid")
    }

    /// The email, or which service account it is.
    fn label(&self) -> String {
        match self.name() {
            Some(name) if self.is_service_account() => format!("service account {name}"),
            _ => self.email().to_string(),
        }
    }
}

impl Named for User {
    fn user_id(&self) -> &str {
        &self.id
    }
    fn email(&self) -> &str {
        &self.email
    }
    fn name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }
}

impl Named for ProjectMember {
    fn user_id(&self) -> &str {
        &self.user_id
    }
    fn email(&self) -> &str {
        &self.user_email
    }
    fn name(&self) -> Option<&str> {
        self.user_display_name.as_deref()
    }
}

impl Named for ProjectMemberCandidate {
    fn user_id(&self) -> &str {
        &self.id
    }
    fn email(&self) -> &str {
        &self.email
    }
    fn name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }
}

/// The one `wanted` names. An ID or an email never matches a name, which can
/// be made to look like someone else's; nor does a person's own name.
fn pick<T: Named>(people: Vec<T>, wanted: &str) -> anyhow::Result<Option<T>> {
    let wanted = wanted.trim();
    let is_id = uuid::Uuid::parse_str(wanted).is_ok();
    let same = |person: &T| {
        if is_id {
            person.user_id().eq_ignore_ascii_case(wanted)
        } else if wanted.contains('@') {
            person.email().eq_ignore_ascii_case(wanted)
        } else {
            person.is_service_account()
                && person
                    .name()
                    .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
        }
    };
    let mut found: Vec<T> = people.into_iter().filter(same).collect();
    // Two accounts can differ only in the case of their email.
    if found.len() > 1
        && let Some(exact) = found.iter().position(|person| person.email() == wanted)
    {
        return Ok(Some(found.swap_remove(exact)));
    }
    if found.len() > 1 {
        let ids: Vec<&str> = found.iter().map(Named::user_id).collect();
        let message = format!("several accounts match {wanted}: {}", ids.join(", "));
        return Err(CliError::new(exit::FAILED, "ambiguous_name", message)
            .with_hint("Pass the ID.")
            .into());
    }
    Ok(found.pop())
}

/// Refuses text that would make a list or a prompt say something else.
fn plain(text: &str, what: &str) -> anyhow::Result<String> {
    let text = text.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(CliError::usage(format!("{what} is empty or has control characters")).into());
    }
    Ok(text.to_string())
}

/// A tester can only be a viewer in an app.
fn check_app_role(account_role: &str, role: AppRole) -> anyhow::Result<()> {
    if account_role == "qa_viewer" && role != AppRole::Viewer {
        return Err(CliError::usage("a tester (qa-viewer) can only be a viewer in an app").into());
    }
    Ok(())
}

fn not_found(code: &str, message: String, hint: &str) -> anyhow::Error {
    CliError::new(exit::NOT_FOUND, code, message)
        .with_hint(hint)
        .into()
}

async fn find_user(api: &Api, wanted: &str) -> anyhow::Result<User> {
    let what = "user lookup";
    let listed = get_all(api, api_url(api, &["users"])?, "users", what).await?;
    let users: Vec<User> = decode(&listed["users"], what)?;
    pick(users, wanted)?.ok_or_else(|| {
        not_found(
            "user_not_found",
            format!("no user {} on this Oore", wanted.trim()),
            "See them with `oore user list`.",
        )
    })
}

async fn members(api: &Api, app_id: &str) -> anyhow::Result<Vec<ProjectMember>> {
    let what = "app member list";
    let listed = get(api, api_url(api, &["projects", app_id, "members"])?, what).await?;
    decode(&listed["members"], what)
}

async fn find_member(api: &Api, app_id: &str, wanted: &str) -> anyhow::Result<ProjectMember> {
    pick(members(api, app_id).await?, wanted)?.ok_or_else(|| {
        not_found(
            "member_not_found",
            format!("{} was not added to this app", wanted.trim()),
            "See who was with `oore app member list`. Owners and admins open every app.",
        )
    })
}

async fn add_to_app(
    api: &Api,
    app_id: &str,
    user_id: &str,
    role: AppRole,
) -> anyhow::Result<Value> {
    let url = api_url(api, &["projects", app_id, "members"])?;
    let body = json!({ "user_id": user_id, "role": role.as_str() });
    call(api, Method::POST, url, Some(&body), "app member add").await
}

async fn list_users(args: UserListArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let mut url = api_url(&api, &["users"])?;
    let search = args.search.as_deref().map(str::trim);
    if let Some(search) = search.filter(|search| !search.is_empty()) {
        url.query_pairs_mut().append_pair("q", search);
    }
    if args.service_accounts {
        url.query_pairs_mut().append_pair("kind", "service");
    }
    let response = get_all(&api, url, "users", "user list").await?;
    if args.json {
        return print_json(&response);
    }
    let list: ListUsersResponse = decode(&response, "user list")?;
    if list.users.is_empty() {
        println!("No users match.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = list
        .users
        .iter()
        .map(|user| {
            let apps = match (user.role.as_str(), user.project_count) {
                ("owner" | "admin", _) => "all".to_string(),
                (_, Some(count)) => count.to_string(),
                (_, None) => "-".to_string(),
            };
            vec![
                user.id.clone(),
                user.label(),
                user.role.clone(),
                user.status.clone(),
                apps,
            ]
        })
        .collect();
    print_table(&["ID", "USER", "ROLE", "STATUS", "APPS"], &rows);
    Ok(())
}

/// What to do next when the invitation itself did not go through.
fn explain_invite(error: anyhow::Error, email: &str, args: &InviteArgs) -> anyhow::Error {
    match error.downcast::<CliError>() {
        Ok(refused) if refused.code == "email_exists" => refused
            .with_hint(
                "Give them an app with `oore app member add`, change what they may do with \
                 `oore user set-role`, or let them back in with `oore user enable`.",
            )
            .into(),
        Ok(held) if held.code == "waiting_for_approval" && !args.apps.is_empty() => {
            let hint = format!(
                "Only the invitation waits. Once a person approves it, add {email} to {} with \
                 `oore app member add`. With --wait this command does both.",
                args.apps.join(", ")
            );
            // Without --json only what is waiting was said.
            if !args.json {
                eprintln!("{hint}");
            }
            held.with_hint(hint).into()
        }
        Ok(other) => other.into(),
        Err(error) => error,
    }
}

async fn invite(args: InviteArgs) -> anyhow::Result<()> {
    wait_for_approval(args.wait);
    if args.role == AccountRole::Admin && !args.apps.is_empty() {
        return Err(CliError::usage("an admin opens every app; leave out --app").into());
    }
    let email = plain(&args.email, "the email")?;
    if email.contains([',', ' ']) {
        return Err(CliError::usage("invite one email at a time").into());
    }
    let api = Api::connect(&args.connection)?;
    // Every app is found before anyone is invited.
    let mut app_ids: Vec<(String, &str)> = Vec::new();
    for app in &args.apps {
        let id = crate::ops::app_id(&api, app).await?;
        if !app_ids.iter().any(|(known, _)| *known == id) {
            app_ids.push((id, app));
        }
    }
    let body = json!({ "email": email, "role": args.role.as_str() });
    let url = api_url(&api, &["users", "invite"])?;
    let invited = call(&api, Method::POST, url, Some(&body), "invitation").await;
    let invited = invited.map_err(|error| explain_invite(error, &email, &args))?;
    let user = decode::<InviteUserResponse>(&invited, "invitation")?.user;

    let role = AppRole::usual_for(args.role.as_str());
    let mut memberships = Vec::new();
    let mut missed = Vec::new();
    let mut failure = None;
    for (app_id, app) in &app_ids {
        match add_to_app(&api, app_id, &user.id, role).await {
            Ok(mut added) => memberships.push(added["member"].take()),
            Err(error) => {
                missed.push(*app);
                failure.get_or_insert(error);
            }
        }
    }
    if let Some(error) = failure {
        return Err(error.context(format!(
            "{} is invited, but was not added to {}; run `oore app member add` for each",
            user.email,
            missed.join(", ")
        )));
    }
    if args.json {
        return print_json(&json!({ "user": invited["user"], "members": memberships }));
    }
    println!("Invited {} as {}.", user.email, user.role);
    if !app_ids.is_empty() {
        let apps: Vec<&str> = app_ids.iter().map(|(_, app)| *app).collect();
        println!("Added to {} as {}.", apps.join(", "), role.as_str());
    } else if args.role != AccountRole::Admin {
        println!(
            "They see no app yet. Add one with `oore app member add {} --app <APP>`.",
            user.email
        );
    }
    println!(
        "Oore sends no email. Send them the address you open Oore at; they sign in with that email."
    );
    Ok(())
}

async fn create_service_account(args: CreateServiceAccountArgs) -> anyhow::Result<()> {
    wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let name = plain(&args.name, "the name")?;
    let body = json!({ "name": name, "role": args.role.as_str() });
    let what = "service account";
    let url = api_url(&api, &["service-accounts"])?;
    let created = call(&api, Method::POST, url, Some(&body), what).await?;
    if args.json {
        return print_json(&created);
    }
    let user = decode::<CreateServiceAccountResponse>(&created, what)?.user;
    println!("Created {} ({}).", user.label(), user.id);
    println!(
        "Give it a token with `oore token create --name <NAME> --service-account {}`.",
        user.id
    );
    Ok(())
}

async fn set_user_role(args: UserSetRoleArgs) -> anyhow::Result<()> {
    wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let user = find_user(&api, &args.user).await?;
    let body = json!({ "role": args.role.as_str() });
    let url = api_url(&api, &["users", &user.id, "role"])?;
    let saved = call(&api, Method::PATCH, url, Some(&body), "user role").await?;
    if args.json {
        return print_json(&saved);
    }
    let saved = decode::<UpdateUserRoleResponse>(&saved, "user role")?.user;
    println!(
        "{} is now {}, was {}.",
        saved.label(),
        saved.role,
        user.role
    );
    Ok(())
}

async fn disable(args: DisableArgs) -> anyhow::Result<()> {
    wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let user = find_user(&api, &args.user).await?;
    let question = format!(
        "Disable {}? Their sessions end and their API tokens are revoked for good.",
        user.label()
    );
    confirm(args.yes, &question)?;
    let url = api_url(&api, &["users", &user.id])?;
    call(&api, Method::DELETE, url, None, "user disable").await?;
    if args.json {
        return print_json(&json!({ "disabled": true, "id": user.id }));
    }
    println!("Disabled {}.", user.label());
    Ok(())
}

async fn enable(args: EnableArgs) -> anyhow::Result<()> {
    wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let user = find_user(&api, &args.user).await?;
    let url = api_url(&api, &["users", &user.id, "enable"])?;
    let saved = call(&api, Method::POST, url, None, "user enable").await?;
    if args.json {
        return print_json(&saved);
    }
    println!("Enabled {}.", user.label());
    Ok(())
}

async fn list_members(args: MemberListArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let app_id = crate::ops::app_or_here(&api, args.app.as_deref()).await?.id;
    let url = api_url(&api, &["projects", &app_id, "members"])?;
    let response = get(&api, url, "app member list").await?;
    if args.json {
        return print_json(&response);
    }
    let members: Vec<ProjectMember> = decode(&response["members"], "app member list")?;
    if members.is_empty() {
        println!("Nobody was added to this app. Owners and admins open every app.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = members
        .iter()
        .map(|member| {
            vec![
                member.user_id.clone(),
                member.label(),
                match member.user_role.as_str() {
                    "owner" | "admin" => format!("every app, as {}", member.user_role),
                    "qa_viewer" => AppRole::Viewer.as_str().to_string(),
                    _ => member.role.to_string(),
                },
            ]
        })
        .collect();
    print_table(&["ID", "USER", "ROLE"], &rows);
    Ok(())
}

async fn add_member(args: MemberAddArgs) -> anyhow::Result<()> {
    wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let app_id = crate::ops::app_id(&api, &args.app).await?;
    let what = "app member lookup";
    // Not the user list, which an app's maintainer cannot read.
    let url = api_url(&api, &["projects", &app_id, "members", "candidates"])?;
    let listed = get(&api, url, what).await?;
    let candidates: Vec<ProjectMemberCandidate> = decode(&listed["candidates"], what)?;
    let Some(user) = pick(candidates, &args.user)? else {
        if let Some(member) = pick(members(&api, &app_id).await?, &args.user)? {
            let message = format!(
                "{} is already {} in {}",
                member.label(),
                member.role,
                args.app
            );
            return Err(CliError::new(exit::FAILED, "already_member", message)
                .with_hint("Change the role with `oore app member set-role`. If they are disabled, `oore user enable` lets them back in.")
                .into());
        }
        return Err(not_found(
            "user_not_found",
            format!("nobody to add named {}", args.user.trim()),
            "Someone without an account needs `oore user invite` first, a disabled one `oore user enable`. Owners and admins open every app.",
        ));
    };
    let role = args.role.unwrap_or(AppRole::usual_for(&user.role));
    check_app_role(&user.role, role)?;
    let added = add_to_app(&api, &app_id, &user.id, role).await?;
    if args.json {
        return print_json(&added);
    }
    let member = decode::<AddProjectMemberResponse>(&added, "app member add")?.member;
    println!(
        "Added {} to {} as {}.",
        member.label(),
        args.app,
        member.role
    );
    Ok(())
}

async fn set_member_role(args: MemberSetRoleArgs) -> anyhow::Result<()> {
    wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let app_id = crate::ops::app_id(&api, &args.app).await?;
    let member = find_member(&api, &app_id, &args.user).await?;
    check_app_role(&member.user_role, args.role)?;
    if matches!(member.user_role.as_str(), "owner" | "admin") {
        let message = format!(
            "{} is an {} and opens every app",
            member.label(),
            member.user_role
        );
        return Err(CliError::new(exit::FAILED, "invalid_user", message)
            .with_hint("Change what they may do with `oore user set-role`.")
            .into());
    }
    let body = json!({ "role": args.role.as_str() });
    let url = api_url(&api, &["projects", &app_id, "members", &member.user_id])?;
    let what = "app member role";
    let saved = call(&api, Method::PATCH, url, Some(&body), what).await?;
    if args.json {
        return print_json(&saved);
    }
    let saved = decode::<UpdateProjectMemberResponse>(&saved, what)?.member;
    println!(
        "{} is now {} in {}, was {}.",
        saved.label(),
        saved.role,
        args.app,
        member.role
    );
    Ok(())
}

async fn remove_member(args: MemberRemoveArgs) -> anyhow::Result<()> {
    wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let app_id = crate::ops::app_id(&api, &args.app).await?;
    let member = find_member(&api, &app_id, &args.user).await?;
    confirm(
        args.yes,
        &format!("Remove {} from {}?", member.label(), args.app),
    )?;
    let url = api_url(&api, &["projects", &app_id, "members", &member.user_id])?;
    call(&api, Method::DELETE, url, None, "app member remove").await?;
    if args.json {
        return print_json(&json!({ "removed": true, "id": member.user_id }));
    }
    println!("Removed {} from {}.", member.label(), args.app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, email: &str, name: &str) -> ProjectMemberCandidate {
        serde_json::from_value(json!({
            "id": id, "email": email, "display_name": name,
            "role": "developer", "status": "active",
        }))
        .unwrap()
    }

    #[test]
    fn nobody_can_be_mistaken_for_another_by_a_chosen_name() {
        let dana = "11111111-1111-4111-8111-111111111111";
        let people = || {
            vec![
                candidate("u1", "service-account+u1@oore.invalid", "dana@example.com"),
                candidate("u2", "service-account+u2@oore.invalid", dana),
                candidate("u3", "mallory@example.com", "deploy-bot"),
                candidate("u4", "service-account+u4@oore.invalid", "Deploy-Bot"),
                candidate(dana, "Dana@example.com", "Dana"),
            ]
        };
        let found = |wanted: &str| pick(people(), wanted).unwrap().map(|person| person.id);
        assert_eq!(found(" dana@example.com ").as_deref(), Some(dana));
        assert_eq!(found(dana).as_deref(), Some(dana));
        assert_eq!(found("deploy-bot").as_deref(), Some("u4"));
        assert_eq!(found("Dana"), None);
    }

    #[test]
    fn emails_that_differ_only_in_case_are_never_guessed_between() {
        let people = || {
            vec![
                candidate("u1", "dana@example.com", ""),
                candidate("u2", "Dana@example.com", ""),
            ]
        };
        let exact = pick(people(), "Dana@example.com").unwrap().unwrap();
        assert_eq!(exact.id, "u2");
        assert!(pick(people(), "DANA@example.com").is_err());
    }
}
