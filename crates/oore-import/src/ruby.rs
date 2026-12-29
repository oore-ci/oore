//! Reads as much Ruby as a Fastfile's lanes need: blocks by `do` and `end`,
//! statements, and calls with literal arguments. Anything else is kept as
//! text, and a lane that has it is not taken apart.

/// A value in a call's arguments.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Str(String),
    Sym(String),
    Num(String),
    Bool(bool),
    List(Vec<Val>),
    Map(Vec<(String, Val)>),
    /// `ENV["NAME"]`.
    Env(String),
    /// Ruby the import does not evaluate.
    Code(String),
}

impl Val {
    /// The value as text, when it is plain text, a symbol or a number.
    pub fn text(&self) -> Option<String> {
        match self {
            Val::Str(text) | Val::Sym(text) | Val::Num(text) => Some(text.clone()),
            Val::Bool(flag) => Some(flag.to_string()),
            _ => None,
        }
    }

    pub fn truthy(&self) -> Option<bool> {
        match self {
            Val::Bool(flag) => Some(*flag),
            _ => None,
        }
    }
}

/// One statement of a lane.
#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Call {
        name: String,
        /// Arguments without a key, in order.
        plain: Vec<Val>,
        named: Vec<(String, Val)>,
        /// The folder of a `Dir.chdir("x") { ... }` around the call.
        dir: Option<String>,
    },
    /// Ruby that is not a plain call.
    Other(String),
}

/// The line without its comment.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut previous = ' ';
    for (at, c) in line.char_indices() {
        match quote {
            Some(open) => {
                if c == open && previous != '\\' {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '#' if previous != '$' => return &line[..at],
                _ => {}
            },
        }
        previous = c;
    }
    line
}

fn first_word(line: &str) -> &str {
    line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("")
}

fn ends_with_do(line: &str) -> bool {
    let line = line.trim_end();
    let head = match line.rfind('|') {
        // `do |lane, options|`
        Some(_) if line.ends_with('|') => {
            let without = &line[..line.len() - 1];
            without
                .rfind('|')
                .map(|at| without[..at].trim_end())
                .unwrap_or(line)
        }
        _ => line,
    };
    head == "do" || head.ends_with(" do") || head.ends_with(")do")
}

/// Whether the line opens a block that a later `end` closes.
pub fn opens(line: &str) -> bool {
    let line = line.trim();
    if line == "end" || line.ends_with(" end") || line.ends_with(";end") {
        return false;
    }
    matches!(
        first_word(line),
        "if" | "unless" | "while" | "until" | "case" | "begin" | "def" | "class" | "module" | "for"
    ) || ends_with_do(line)
        || line.contains("= if ")
        || line.contains("= case ")
        || line.contains("= begin")
}

pub fn closes(line: &str) -> bool {
    let line = line.trim();
    line == "end"
        || line.starts_with("end ")
        || line.starts_with("end)")
        || line.starts_with("end.")
        || line.starts_with("end,")
}

/// A block of a Fastfile with the lines right inside it.
#[derive(Debug, Clone, Default)]
pub struct Block {
    /// The line that opened it, such as `lane :beta do |options|`.
    pub head: String,
    pub lines: Vec<String>,
    pub blocks: Vec<Block>,
    /// Blocks and lines in the order they came: `true` is the next block.
    pub order: Vec<bool>,
}

/// The file as nested blocks. The outermost block is the file itself.
pub fn blocks(text: &str) -> Block {
    let mut stack = vec![Block::default()];
    for raw in text.lines() {
        let line = strip_comment(raw).trim_end();
        if line.trim().is_empty() {
            continue;
        }
        if closes(line) && stack.len() > 1 {
            let done = stack.pop().unwrap_or_default();
            if let Some(parent) = stack.last_mut() {
                parent.blocks.push(done);
                parent.order.push(true);
            }
            continue;
        }
        if opens(line) {
            stack.push(Block {
                head: line.trim().to_string(),
                ..Block::default()
            });
            continue;
        }
        if let Some(top) = stack.last_mut() {
            top.lines.push(line.to_string());
            top.order.push(false);
        }
    }
    while stack.len() > 1 {
        let done = stack.pop().unwrap_or_default();
        if let Some(parent) = stack.last_mut() {
            parent.blocks.push(done);
            parent.order.push(true);
        }
    }
    stack.pop().unwrap_or_default()
}

fn balance(text: &str) -> i32 {
    let mut depth = 0;
    let mut quote: Option<char> = None;
    let mut previous = ' ';
    for c in text.chars() {
        match quote {
            Some(open) => {
                if c == open && previous != '\\' {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                _ => {}
            },
        }
        previous = c;
    }
    depth
}

/// Lines joined into statements: a call's arguments often span lines.
pub fn statements(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for line in lines {
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(line.trim());
        let open = balance(&current) > 0;
        let continues = [",", "\\", "+", "&&", "||", "."]
            .iter()
            .any(|end| current.trim_end().ends_with(end));
        if !open && !continues {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Reader<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn skip_space(&mut self) {
        self.at += self.rest().len() - self.rest().trim_start().len();
    }

    fn eat(&mut self, token: &str) -> bool {
        self.skip_space();
        if self.rest().starts_with(token) {
            self.at += token.len();
            true
        } else {
            false
        }
    }

    fn word(&mut self) -> &'a str {
        let rest = self.rest();
        let len = rest
            .char_indices()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
            .map_or(rest.len(), |(at, _)| at);
        self.at += len;
        &rest[..len]
    }

    fn string(&mut self) -> Option<Val> {
        let quote = self.rest().chars().next()?;
        let mut out = String::new();
        let mut code = false;
        let mut chars = self.rest().char_indices().skip(1).peekable();
        while let Some((at, c)) = chars.next() {
            if c == '\\' {
                if let Some((_, next)) = chars.next() {
                    out.push(match next {
                        'n' if quote == '"' => '\n',
                        't' if quote == '"' => '\t',
                        other => other,
                    });
                }
                continue;
            }
            if c == quote {
                let raw = &self.rest()[..=at];
                self.at += at + 1;
                return Some(if code {
                    Val::Code(raw.to_string())
                } else {
                    Val::Str(out)
                });
            }
            if c == '#' && quote == '"' && chars.peek().is_some_and(|(_, next)| *next == '{') {
                code = true;
            }
            out.push(c);
        }
        None
    }

    /// Ruby up to the next `,` or closing bracket at this depth.
    fn code(&mut self) -> Val {
        let rest = self.rest();
        let mut depth = 0;
        let mut quote: Option<char> = None;
        let mut end = rest.len();
        for (at, c) in rest.char_indices() {
            match quote {
                Some(open) => {
                    if c == open {
                        quote = None;
                    }
                }
                None => match c {
                    '"' | '\'' => quote = Some(c),
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' if depth == 0 => {
                        end = at;
                        break;
                    }
                    ')' | ']' | '}' => depth -= 1,
                    ',' if depth == 0 => {
                        end = at;
                        break;
                    }
                    _ => {}
                },
            }
        }
        self.at += end;
        Val::Code(rest[..end].trim().to_string())
    }

    fn value(&mut self) -> Val {
        self.skip_space();
        let start = self.at;
        let rest = self.rest();
        let value = match rest.chars().next() {
            Some('"' | '\'') => self.string(),
            Some(':') if rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') => {
                self.at += 1;
                Some(Val::Sym(self.word().to_string()))
            }
            Some('[') => {
                self.at += 1;
                let mut items = Vec::new();
                loop {
                    if self.eat("]") {
                        break Some(Val::List(items));
                    }
                    if self.rest().is_empty() {
                        break None;
                    }
                    items.push(self.value());
                    self.eat(",");
                }
            }
            Some('{') => {
                self.at += 1;
                let (_, named) = self.args("}");
                Some(Val::Map(named))
            }
            Some(c) if c.is_ascii_digit() || c == '-' => {
                let len = rest
                    .char_indices()
                    .find(|(at, c)| {
                        !(c.is_ascii_digit() || *c == '.' || *c == '_' || (*at == 0 && *c == '-'))
                    })
                    .map_or(rest.len(), |(at, _)| at);
                self.at += len;
                Some(Val::Num(rest[..len].replace('_', "")))
            }
            _ => {
                let mut probe = Reader {
                    text: self.text,
                    at: self.at,
                };
                let word = probe.word();
                match word {
                    "true" | "false" => {
                        self.at = probe.at;
                        Some(Val::Bool(word == "true"))
                    }
                    "ENV" => {
                        let name = if probe.eat("[") || probe.eat(".fetch(") {
                            probe.skip_space();
                            match probe.string() {
                                Some(Val::Str(name)) if probe.eat("]") || probe.eat(")") => {
                                    Some(name)
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        name.map(|name| {
                            self.at = probe.at;
                            Val::Env(name)
                        })
                    }
                    _ => None,
                }
            }
        };
        // A literal followed by more Ruby (`"a" + b`, `x.strip`) is code.
        let clean = {
            let after = self.rest().trim_start();
            after.is_empty() || after.starts_with([',', ')', ']', '}']) || after.starts_with("=>")
        };
        match value {
            Some(value) if clean => value,
            _ => {
                self.at = start;
                self.code()
            }
        }
    }

    /// Arguments up to `close`: plain ones and `key: value` ones.
    fn args(&mut self, close: &str) -> (Vec<Val>, Vec<(String, Val)>) {
        let mut plain = Vec::new();
        let mut named = Vec::new();
        loop {
            self.skip_space();
            if self.rest().is_empty() || (!close.is_empty() && self.eat(close)) {
                break;
            }
            let start = self.at;
            // `key: value`
            let key = self.word();
            if !key.is_empty() && self.rest().starts_with(':') && !self.rest().starts_with("::") {
                self.at += 1;
                let value = self.value();
                named.push((key.to_string(), value));
            } else {
                self.at = start;
                let value = self.value();
                // `"key" => value` and `:key => value`
                if self.eat("=>") {
                    let key = value.text().unwrap_or_default();
                    let value = self.value();
                    named.push((key, value));
                } else {
                    plain.push(value);
                }
            }
            if !self.eat(",") {
                self.skip_space();
                if !close.is_empty() {
                    self.eat(close);
                }
                break;
            }
        }
        (plain, named)
    }
}

fn is_call_name(word: &str) -> bool {
    !word.is_empty()
        && word.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && !matches!(
            word,
            "if" | "unless"
                | "return"
                | "raise"
                | "next"
                | "break"
                | "yield"
                | "puts"
                | "require"
                | "else"
                | "elsif"
                | "rescue"
                | "ensure"
                | "when"
                | "then"
                | "not"
        )
}

fn call(text: &str, dir: Option<String>) -> Stmt {
    let other = || Stmt::Other(text.to_string());
    let mut reader = Reader { text, at: 0 };
    reader.skip_space();
    let mut name = reader.word();
    // `key = action(...)`: the result is kept, the call is what matters.
    if is_call_name(name)
        && reader.rest().trim_start().starts_with('=')
        && !reader.rest().trim_start().starts_with("==")
    {
        reader.eat("=");
        reader.skip_space();
        name = reader.word();
    }
    if !is_call_name(name) {
        return other();
    }
    let rest = reader.rest();
    let (plain, named) = if rest.starts_with('(') {
        reader.at += 1;
        let args = reader.args(")");
        if !reader.rest().trim().is_empty() {
            return other(); // `action(...).something`, `action(...) if x`
        }
        args
    } else if rest.trim().is_empty() {
        (Vec::new(), Vec::new())
    } else if rest.starts_with(' ')
        && !rest
            .trim_start()
            .starts_with(['=', '+', '-', '*', '/', '<', '>', '&', '|', '?', '.'])
    {
        let args = reader.args("");
        if !reader.rest().trim().is_empty() {
            return other();
        }
        args
    } else {
        return other();
    };
    let modifier = |value: &Val| matches!(value, Val::Code(code) if code.contains(" if ") || code.contains(" unless ") || code.starts_with("if ") || code.starts_with("unless "));
    if plain.iter().any(modifier) || named.iter().any(|(_, value)| modifier(value)) {
        return other();
    }
    Stmt::Call {
        name: name.to_string(),
        plain,
        named,
        dir,
    }
}

/// Reads one statement.
pub fn statement(text: &str) -> Stmt {
    let text = text.trim();
    // `Dir.chdir("..") { sh("...") }`
    if let Some(rest) = text.strip_prefix("Dir.chdir(") {
        let mut reader = Reader { text: rest, at: 0 };
        if let Val::Str(dir) = reader.value()
            && reader.eat(")")
            && reader.eat("{")
            && let Some(inner) = reader.rest().trim().strip_suffix('}')
            && !inner.contains(';')
        {
            return call(inner.trim(), Some(dir));
        }
        return Stmt::Other(text.to_string());
    }
    call(text, None)
}

/// Every `ENV["NAME"]` and `ENV.fetch("NAME")` in the text, and the names
/// the text sets itself.
pub fn env_names(text: &str) -> (Vec<String>, Vec<String>) {
    let mut read = Vec::new();
    let mut set = Vec::new();
    for line in text.lines() {
        let line = strip_comment(line);
        let mut rest = line;
        while let Some(at) = rest.find("ENV") {
            rest = &rest[at + 3..];
            let Some(open) = rest
                .strip_prefix('[')
                .or_else(|| rest.strip_prefix(".fetch("))
            else {
                continue;
            };
            let Some(quote) = open.chars().next().filter(|c| *c == '"' || *c == '\'') else {
                continue;
            };
            let Some(len) = open[1..].find(quote) else {
                continue;
            };
            let name = open[1..=len].to_string();
            let after = open[len + 2..].trim_start_matches([']', ')']).trim_start();
            let list = if after.starts_with('=') && !after.starts_with("==") {
                &mut set
            } else {
                &mut read
            };
            if !list.contains(&name) {
                list.push(name);
            }
        }
    }
    (read, set)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(stmt: &Stmt, key: &str) -> Option<Val> {
        match stmt {
            Stmt::Call { named, .. } => named
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone()),
            Stmt::Other(_) => None,
        }
    }

    #[test]
    fn calls_with_literal_arguments_are_read() {
        let stmt = statement(
            "gradle(task: 'bundle', build_type: \"Release\", properties: { \"a.b\" => 4, c: true })",
        );
        assert_eq!(named(&stmt, "task"), Some(Val::Str("bundle".into())));
        assert_eq!(
            named(&stmt, "properties"),
            Some(Val::Map(vec![
                ("a.b".into(), Val::Num("4".into())),
                ("c".into(), Val::Bool(true))
            ]))
        );
        let stmt = statement(
            "upload_to_testflight groups: [\"QA\", \"Team\"], api_key: api_key, key: ENV[\"K\"]",
        );
        assert_eq!(
            named(&stmt, "groups"),
            Some(Val::List(vec![
                Val::Str("QA".into()),
                Val::Str("Team".into())
            ]))
        );
        assert_eq!(named(&stmt, "api_key"), Some(Val::Code("api_key".into())));
        assert_eq!(named(&stmt, "key"), Some(Val::Env("K".into())));
        assert!(
            matches!(statement("api_key = app_store_connect_api_key(key_id: ENV['A'])"), Stmt::Call { name, .. } if name == "app_store_connect_api_key")
        );
        assert!(
            matches!(statement("ensure_git_status_clean"), Stmt::Call { name, .. } if name == "ensure_git_status_clean")
        );
    }

    #[test]
    fn ruby_that_is_not_a_plain_call_is_kept_as_text() {
        for text in [
            "x = a + b",
            "build_app(scheme: s) if release",
            "UI.message('hi')",
            "foo(1).bar",
            "sh(\"a\") unless ok",
        ] {
            assert!(matches!(statement(text), Stmt::Other(_)), "{text}");
        }
    }

    #[test]
    fn a_shell_call_in_another_folder_keeps_the_folder() {
        let stmt = statement("Dir.chdir(\"../..\") { sh(\"flutter\", \"build\", \"apk\") }");
        assert!(
            matches!(&stmt, Stmt::Call { name, dir: Some(dir), plain, .. } if name == "sh" && dir == "../.." && plain.len() == 3)
        );
    }

    #[test]
    fn blocks_nest_by_do_and_end() {
        let file = blocks(
            "platform :ios do\n  lane :beta do |options|\n    if x\n      a\n    end\n    b(c: 1,\n      d: 2)\n  end\nend\n",
        );
        let platform = &file.blocks[0];
        assert_eq!(platform.head, "platform :ios do");
        let lane = &platform.blocks[0];
        assert_eq!(lane.head, "lane :beta do |options|");
        assert_eq!(lane.blocks.len(), 1);
        assert_eq!(statements(&lane.lines), ["b(c: 1, d: 2)"]);
    }

    #[test]
    fn environment_names_read_and_set_are_found() {
        let (read, set) = env_names("ENV[\"A\"] = \"1\"\nx(ENV['B'], ENV.fetch(\"C\")) # ENV['D']");
        assert_eq!(read, ["B", "C"]);
        assert_eq!(set, ["A"]);
    }
}
