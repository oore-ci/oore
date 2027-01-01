//! GitHub Actions expressions, `${{ ... }}`: the few an import can work out
//! ahead of a build, and the shell text that stands for the rest.

use std::collections::BTreeMap;

use crate::assemble::ROOT;

/// What is known while reading one job.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub matrix: BTreeMap<String, String>,
    pub inputs: BTreeMap<String, String>,
    /// Plain values of `env`, for `env.NAME` outside a script.
    pub env: BTreeMap<String, String>,
    /// `macOS` or `Linux`, from `runs-on`.
    pub os: Option<&'static str>,
}

/// Where an expression stands: in a script the shell fills in variables,
/// elsewhere only a value known now will do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Script,
    Value,
}

fn split_top<'a>(text: &'a str, operator: &str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut quoted = false;
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\'' => quoted = !quoted,
            b'(' | b'[' if !quoted => depth += 1,
            b')' | b']' if !quoted => depth -= 1,
            _ if !quoted && depth == 0 && text[at..].starts_with(operator) => {
                parts.push(text[start..at].trim());
                at += operator.len();
                start = at;
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    parts.push(text[start..].trim());
    parts
}

fn literal(text: &str) -> Option<String> {
    let text = text.trim();
    if text.len() >= 2
        && text.starts_with('\'')
        && text.ends_with('\'')
        && !text[1..text.len() - 1].contains('\'')
    {
        return Some(text[1..text.len() - 1].to_string());
    }
    if matches!(text, "true" | "false") || (!text.is_empty() && text.parse::<f64>().is_ok()) {
        return Some(text.to_string());
    }
    None
}

fn is_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The value of one expression, without its `${{ }}`. `None` when only
/// GitHub knows it.
pub fn eval(expr: &str, scope: &Scope, place: Place) -> Option<String> {
    let expr = expr.trim();
    let alternatives = split_top(expr, "||");
    if alternatives.len() > 1 {
        // `inputs.lane || 'beta'`: the first that has a value.
        return alternatives
            .into_iter()
            .filter_map(|part| eval(part, scope, place))
            .find(|value| !value.is_empty() && value != "false");
    }
    if let Some(value) = literal(expr) {
        return Some(value);
    }
    let (root, rest) = expr.split_once('.')?;
    if !is_name(rest) {
        return None;
    }
    match root {
        "secrets" if rest == "GITHUB_TOKEN" => None,
        "secrets" => Some(format!("${{{{ secrets.{rest} }}}}")),
        // Repository variables live with the secrets in Oore.
        "vars" => Some(format!("${{{{ secrets.{rest} }}}}")),
        "matrix" => scope.matrix.get(rest).cloned(),
        "inputs" => scope.inputs.get(rest).cloned(),
        "env" => match scope.env.get(rest) {
            Some(value) if !value.contains("${{") => Some(value.clone()),
            _ if place == Place::Script => Some(format!("${rest}")),
            _ => None,
        },
        "runner" => match rest {
            "os" => scope.os.map(str::to_string),
            "temp" if place == Place::Script => Some("${TMPDIR:-/tmp}".to_string()),
            _ => None,
        },
        "github" if place == Place::Script => Some(
            match rest {
                "sha" => "$COMMIT_SHA",
                "ref_name" | "head_ref" => "$BRANCH",
                "run_number" => "$BUILD_NUMBER",
                "run_id" => "$BUILD_ID",
                "workspace" => ROOT,
                _ => return None,
            }
            .to_string(),
        ),
        _ => None,
    }
}

/// The text with every `${{ }}` worked out, or the first expression that
/// could not be.
pub fn fill(text: &str, scope: &Scope, place: Place) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("${{") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 3..];
        let Some(end) = after.find("}}") else {
            return Err(rest[at..].trim().to_string());
        };
        let expr = after[..end].trim();
        match eval(expr, scope, place) {
            Some(value) => out.push_str(&value),
            None => return Err(expr.to_string()),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn bare(expr: &str) -> &str {
    let expr = expr.trim();
    expr.strip_prefix("${{")
        .and_then(|inner| inner.strip_suffix("}}"))
        .unwrap_or(expr)
        .trim()
}

fn call_args<'a>(expr: &'a str, function: &str) -> Option<Vec<&'a str>> {
    let inner = expr
        .strip_prefix(function)?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')?;
    Some(split_top(inner, ","))
}

/// Whether an `if:` holds, when that can be known now.
pub fn holds(expr: &str, scope: &Scope) -> Option<bool> {
    let expr = bare(expr);
    let any = split_top(expr, "||");
    if any.len() > 1 {
        let parts: Vec<Option<bool>> = any.into_iter().map(|part| holds(part, scope)).collect();
        return if parts.contains(&Some(true)) {
            Some(true)
        } else if parts.iter().all(|part| *part == Some(false)) {
            Some(false)
        } else {
            None
        };
    }
    let all = split_top(expr, "&&");
    if all.len() > 1 {
        let parts: Vec<Option<bool>> = all.into_iter().map(|part| holds(part, scope)).collect();
        return if parts.contains(&Some(false)) {
            Some(false)
        } else if parts.iter().all(|part| *part == Some(true)) {
            Some(true)
        } else {
            None
        };
    }
    if let Some(inner) = expr
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
    {
        return holds(inner, scope);
    }
    match expr.replace(' ', "").as_str() {
        "always()" | "success()" | "!cancelled()" | "!failure()" | "true" => return Some(true),
        "failure()" | "cancelled()" | "false" => return Some(false),
        _ => {}
    }
    if let Some(inner) = expr.strip_prefix('!') {
        return holds(inner, scope).map(|value| !value);
    }
    for (operator, equal) in [("==", true), ("!=", false)] {
        if let [left, right] = split_top(expr, operator).as_slice() {
            let left = eval(left, scope, Place::Value)?;
            let right = eval(right, scope, Place::Value)?;
            if left.contains("${{") || right.contains("${{") {
                return None;
            }
            return Some(left.eq_ignore_ascii_case(&right) == equal);
        }
    }
    for (function, test) in [
        (
            "contains",
            (|a: &str, b: &str| a.contains(b)) as fn(&str, &str) -> bool,
        ),
        ("startsWith", |a, b| a.starts_with(b)),
        ("endsWith", |a, b| a.ends_with(b)),
    ] {
        if let Some(args) = call_args(expr, function)
            && let [left, right] = args.as_slice()
        {
            let left = eval(left, scope, Place::Value)?.to_ascii_lowercase();
            let right = eval(right, scope, Place::Value)?.to_ascii_lowercase();
            return Some(test(&left, &right));
        }
    }
    let value = eval(expr, scope, Place::Value)?;
    (!value.contains("${{")).then(|| !value.is_empty() && value != "false")
}

/// What an `if:` on a job says about the events that start it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Narrow {
    /// Not on pull requests.
    NoPullRequests,
    OnlyPullRequests,
    /// Only when started by hand.
    Manual,
    Branch(String),
    Tags,
}

/// Reads an `if:` as limits on events. `Err` holds the parts that are
/// something else.
pub fn narrowing(expr: &str, scope: &Scope) -> (Vec<Narrow>, Vec<String>) {
    let mut narrow = Vec::new();
    let mut other = Vec::new();
    for clause in split_top(bare(expr), "&&") {
        let tight = clause
            .replace([' ', '"'], "")
            .replace("github.event_name", "event");
        let tight = tight.trim_start_matches('(').trim_end_matches(')');
        let found = match tight {
            "event=='push'" | "event!='pull_request'" => Some(Narrow::NoPullRequests),
            "event=='pull_request'" => Some(Narrow::OnlyPullRequests),
            "event=='workflow_dispatch'" => Some(Narrow::Manual),
            "startsWith(github.ref,'refs/tags/'"
            | "startsWith(github.ref,'refs/tags'"
            | "github.ref_type=='tag'" => Some(Narrow::Tags),
            _ => tight
                .strip_prefix("github.ref=='refs/heads/")
                .and_then(|rest| rest.strip_suffix('\''))
                .or_else(|| {
                    tight
                        .strip_prefix("github.ref_name=='")
                        .and_then(|rest| rest.strip_suffix('\''))
                })
                .map(|branch| Narrow::Branch(branch.to_string())),
        };
        match found {
            Some(found) => narrow.push(found),
            None if holds(clause, scope) == Some(true) => {}
            None => other.push(clause.to_string()),
        }
    }
    (narrow, other)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Scope {
        let mut scope = Scope {
            os: Some("macOS"),
            ..Scope::default()
        };
        scope.matrix.insert("os".into(), "macos-latest".into());
        scope.inputs.insert("lane".into(), "beta".into());
        scope.env.insert("FLAVOR".into(), "prod".into());
        scope
    }

    #[test]
    fn expressions_become_values_or_shell_text() {
        let scope = scope();
        let script = |text: &str| fill(text, &scope, Place::Script);
        assert_eq!(
            script("fastlane ${{ inputs.lane || 'alpha' }}").unwrap(),
            "fastlane beta"
        );
        assert_eq!(
            script("echo ${{ github.sha }} ${{ env.OTHER }} ${{ env.FLAVOR }}").unwrap(),
            "echo $COMMIT_SHA $OTHER prod"
        );
        assert_eq!(
            script("k=${{ secrets.KEY }}").unwrap(),
            "k=${{ secrets.KEY }}"
        );
        assert_eq!(
            script("${{ steps.a.outputs.b }}").unwrap_err(),
            "steps.a.outputs.b"
        );
        assert_eq!(
            fill("${{ github.sha }}", &scope, Place::Value).unwrap_err(),
            "github.sha"
        );
        assert_eq!(
            script("${{ secrets.GITHUB_TOKEN }}").unwrap_err(),
            "secrets.GITHUB_TOKEN"
        );
    }

    #[test]
    fn conditions_that_can_be_known_are_known() {
        let scope = scope();
        assert_eq!(holds("matrix.os == 'macos-latest'", &scope), Some(true));
        assert_eq!(holds("${{ runner.os != 'macOS' }}", &scope), Some(false));
        assert_eq!(
            holds("startsWith(matrix.os, 'macos') && always()", &scope),
            Some(true)
        );
        assert_eq!(holds("failure()", &scope), Some(false));
        assert_eq!(holds("github.event_name == 'push'", &scope), None);
        assert_eq!(
            holds("failure() && github.event_name == 'push'", &scope),
            Some(false)
        );
    }

    #[test]
    fn a_job_condition_narrows_the_events() {
        let scope = scope();
        assert_eq!(
            narrowing(
                "github.event_name == 'push' && github.ref == 'refs/heads/main'",
                &scope
            ),
            (
                vec![Narrow::NoPullRequests, Narrow::Branch("main".into())],
                vec![]
            )
        );
        assert_eq!(
            narrowing("startsWith(github.ref, 'refs/tags/')", &scope).0,
            [Narrow::Tags]
        );
        assert_eq!(
            narrowing("github.actor != 'dependabot[bot]'", &scope).1,
            ["github.actor != 'dependabot[bot]'"]
        );
    }
}
