//! Reading the shell scripts of another CI's steps: which command builds
//! which platform, which lines only set up signing, and which variables a
//! script reads.

use std::collections::BTreeSet;

use crate::model::Platform;

/// The script without the indentation its lines share.
pub fn dedent(script: &str) -> String {
    let indent = script
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out = script
        .lines()
        .map(|line| {
            if line.trim().is_empty() {
                ""
            } else {
                line[indent..].trim_end()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    while out.ends_with('\n') {
        out.pop();
    }
    out.trim_start_matches('\n').to_string()
}

fn heredoc_end(line: &str) -> Option<String> {
    let at = line.find("<<")?;
    let rest = line[at + 2..].trim_start_matches('-').trim_start();
    if rest.starts_with('<') {
        return None; // a here-string
    }
    let word: String = rest
        .trim_start_matches(['\'', '"', '\\'])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!word.is_empty()).then_some(word)
}

fn opens_block(line: &str) -> bool {
    let line = line.trim();
    let first = line.split_whitespace().next().unwrap_or("");
    matches!(
        first,
        "if" | "for" | "while" | "until" | "case" | "function" | "select" | "{" | "("
    ) || line.ends_with('{')
        || line.ends_with("()")
        || line.ends_with("&&")
        || line.ends_with("||")
        || line.ends_with('|')
}

/// The script as commands that stand on their own: a line with its `\`
/// continuations, or a command with its here-document. `None` when the
/// script has blocks (`if`, loops, functions), where taking a line out
/// could change what the rest does.
pub fn units(script: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut lines = script.lines();
    while let Some(line) = lines.next() {
        if !line.trim_start().starts_with('#') && opens_block(line) {
            return None;
        }
        let mut unit = line.to_string();
        let mut last = line;
        while last.trim_end().ends_with('\\') {
            let Some(next) = lines.next() else { break };
            unit.push('\n');
            unit.push_str(next);
            last = next;
        }
        if !line.trim_start().starts_with('#')
            && let Some(end) = heredoc_end(&unit)
        {
            for next in lines.by_ref() {
                unit.push('\n');
                unit.push_str(next);
                if next.trim() == end {
                    break;
                }
            }
        }
        out.push(unit);
    }
    Some(out)
}

/// The commands of a script, comments left out, each on one line.
fn commands(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for line in script.lines() {
        let line = line.trim();
        if current.is_empty() && line.starts_with('#') {
            continue;
        }
        if let Some(head) = line.strip_suffix('\\') {
            current.push_str(head);
            current.push(' ');
            continue;
        }
        current.push_str(line);
        for part in current.split(['|', ';', '&']) {
            if !part.trim().is_empty() {
                out.push(part.trim().to_string());
            }
        }
        current.clear();
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

fn gradle_builds(words: &[&str]) -> bool {
    let Some(at) = words.iter().position(|word| {
        let word = word.rsplit('/').next().unwrap_or(word);
        matches!(word, "gradlew" | "gradle" | "gradlew.bat")
    }) else {
        return false;
    };
    words[at + 1..].iter().any(|word| {
        let task = word.rsplit(':').next().unwrap_or(word);
        (task.starts_with("assemble") || task.starts_with("bundle"))
            && !task.ends_with("AndroidTest")
            && !task.ends_with("UnitTest")
            && !task.contains('=')
    })
}

fn value_after<'a>(words: &[&'a str], flags: &[&str]) -> Option<&'a str> {
    for (at, word) in words.iter().enumerate() {
        for flag in flags {
            if word == flag {
                return words.get(at + 1).copied();
            }
            if let Some(value) = word
                .strip_prefix(flag)
                .and_then(|rest| rest.strip_prefix('='))
            {
                return Some(value);
            }
        }
    }
    None
}

fn command_platform(command: &str) -> Option<Platform> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let has = |name: &str| {
        words
            .iter()
            .any(|word| word.trim_matches(['"', '\'']) == name)
    };
    if has("flutter") {
        let at = words.iter().position(|word| *word == "build")?;
        return match *words.get(at + 1)? {
            "apk" | "appbundle" | "aab" => Some(Platform::Android),
            "ipa" | "ios" => Some(Platform::Ios),
            "macos" => Some(Platform::Macos),
            _ => None,
        };
    }
    if gradle_builds(&words) {
        return Some(Platform::Android);
    }
    if has("xcodebuild") && has("archive") {
        let mac = command.contains("platform=macOS") || command.contains("macosx");
        return Some(if mac { Platform::Macos } else { Platform::Ios });
    }
    if has("xcode-project") && has("build-ipa") {
        return Some(Platform::Ios);
    }
    if has("react-native") && has("build-android") {
        return Some(Platform::Android);
    }
    if has("cordova") && has("build") || has("ionic") && has("cordova") && has("build") {
        if has("android") {
            return Some(Platform::Android);
        }
        if has("ios") {
            return Some(Platform::Ios);
        }
    }
    if has("eas") && has("build") {
        return match value_after(&words, &["--platform", "-p"]) {
            Some("android") => Some(Platform::Android),
            Some("ios") => Some(Platform::Ios),
            _ => None,
        };
    }
    if has("patrol") && has("build") {
        if has("android") {
            return Some(Platform::Android);
        }
        if has("ios") {
            return Some(Platform::Ios);
        }
    }
    let dotnet = words
        .first()
        .is_some_and(|word| word.to_ascii_lowercase().contains("dotnet"));
    if dotnet && (has("publish") || has("build")) {
        let framework = value_after(&words, &["-f", "--framework"]).unwrap_or("");
        if framework.contains("-android") {
            return Some(Platform::Android);
        }
        if framework.contains("-ios") {
            return Some(Platform::Ios);
        }
        if framework.contains("-maccatalyst") {
            return Some(Platform::Macos);
        }
    }
    None
}

/// The platforms a script builds, in the order it builds them.
pub fn build_platforms(script: &str) -> Vec<Platform> {
    let mut out = Vec::new();
    for command in commands(script) {
        if let Some(platform) = command_platform(&command)
            && !out.contains(&platform)
        {
            out.push(platform);
        }
    }
    out
}

/// What kind of signing a command only prepares, when that is all it does.
/// Oore signs builds itself, so such a command is left out.
pub fn signing_setup(unit: &str) -> Option<Platform> {
    let code = unit
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    const IOS: [&str; 16] = [
        "keychain initialize",
        "keychain add-certificates",
        "keychain use-login",
        "app-store-connect fetch-signing-files",
        "xcode-project use-profiles",
        "security create-keychain",
        "security import",
        "security set-key-partition-list",
        "security unlock-keychain",
        "security default-keychain",
        "security list-keychains",
        "security list-keychain",
        "security set-keychain-settings",
        "security delete-keychain",
        "Provisioning\\ Profiles",
        "Provisioning Profiles",
    ];
    if IOS.iter().any(|needle| code.contains(needle)) {
        return Some(Platform::Ios);
    }
    let decodes = code.contains("base64")
        && ["--decode", " -d", " -D", " -di"]
            .iter()
            .any(|flag| code.contains(flag));
    let lower = code.to_ascii_lowercase();
    if decodes {
        if [".p12", ".mobileprovision", "certificate", "provision"]
            .iter()
            .any(|needle| lower.contains(needle))
        {
            return Some(Platform::Ios);
        }
        if [".jks", ".keystore", "keystore"]
            .iter()
            .any(|needle| lower.contains(needle))
        {
            return Some(Platform::Android);
        }
    }
    let writes = code.contains('>') || code.contains("tee ");
    if writes && (lower.contains("key.properties") || lower.contains("keystore.properties")) {
        return Some(Platform::Android);
    }
    None
}

/// Whether a script, kept whole, still sets up signing somewhere.
pub fn mentions_signing(script: &str) -> Option<Platform> {
    script.lines().find_map(signing_setup).or_else(|| {
        let lower = script.to_ascii_lowercase();
        (lower.contains("key.properties") && script.contains('>')).then_some(Platform::Android)
    })
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Rewrites `$NAME` and `${NAME}` where `map` gives a replacement. A
/// replacement is shell text, such as `$BRANCH`.
pub fn map_vars(script: &str, map: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(script.len());
    let mut rest = script;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let escaped = out.ends_with('\\');
        let (braced, body) = match after.strip_prefix('{') {
            Some(body) => (true, body),
            None => (false, after),
        };
        let len = body.chars().take_while(|c| is_name_char(*c)).count();
        let name = &body[..len];
        let replacement = (!escaped && len > 0).then(|| map(name)).flatten();
        match replacement {
            Some(replacement) if !braced => {
                out.push_str(&replacement);
                rest = &body[len..];
            }
            Some(replacement) if body[len..].starts_with('}') => {
                // `${NEW}` keeps a following letter apart from the name.
                match replacement.strip_prefix('$') {
                    Some(new) if new.chars().all(is_name_char) => {
                        out.push_str(&format!("${{{new}}}"));
                    }
                    _ => out.push_str(&replacement),
                }
                rest = &body[len + 1..];
            }
            Some(replacement) => {
                // `${NAME:-fallback}` and the like: only a plain rename fits.
                match replacement.strip_prefix('$') {
                    Some(new) if new.chars().all(is_name_char) => {
                        out.push_str("${");
                        out.push_str(new);
                    }
                    _ => {
                        out.push_str("${");
                        out.push_str(name);
                    }
                }
                rest = &body[len..];
            }
            None => {
                out.push('$');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The variables a script reads, written in capitals: `$NAME`, `${NAME}`.
pub fn read_vars(script: &str) -> BTreeSet<String> {
    let found = std::cell::RefCell::new(BTreeSet::new());
    map_vars(script, &|name| {
        let shouts = name.len() > 1
            && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if shouts {
            found.borrow_mut().insert(name.to_string());
        }
        None
    });
    found.into_inner()
}

/// The variables a script sets itself: `NAME=`, `export NAME=`,
/// `read NAME`, `for NAME in`.
pub fn set_vars(script: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in script.lines() {
        let mut words = line.split_whitespace().peekable();
        while let Some(word) = words.next() {
            if matches!(
                word,
                "export" | "local" | "declare" | "readonly" | "read" | "for"
            ) {
                if let Some(next) = words.peek() {
                    let name: String = next.chars().take_while(|c| is_name_char(*c)).collect();
                    if !name.is_empty() {
                        out.insert(name);
                    }
                }
                continue;
            }
            let name: String = word.chars().take_while(|c| is_name_char(*c)).collect();
            if !name.is_empty() && word[name.len()..].starts_with('=') {
                out.insert(name);
            }
        }
    }
    out
}

/// Takes `flag` and its value out of a command, with the `\` line it stood
/// alone on.
pub fn strip_flag(script: &str, flag: &str) -> String {
    let mut out = Vec::new();
    for line in script.lines() {
        let Some(at) = line.find(flag) else {
            out.push(line.to_string());
            continue;
        };
        let before = &line[..at];
        let mut after = &line[at + flag.len()..];
        after = match after.strip_prefix('=') {
            Some(value) => value.trim_start_matches(|c: char| !c.is_whitespace()),
            None => after
                .trim_start()
                .trim_start_matches(|c: char| !c.is_whitespace()),
        };
        let joined = format!("{}{}", before.trim_end(), after);
        if joined.trim().is_empty() || joined.trim() == "\\" {
            // The flag had the line to itself. The line before must not
            // promise a continuation that no longer comes.
            if joined.trim().is_empty()
                && let Some(last) = out.last_mut()
                && let Some(head) = last.trim_end().strip_suffix('\\')
            {
                *last = head.trim_end().to_string();
            }
            continue;
        }
        out.push(joined);
    }
    out.join("\n")
}

/// The folder a script has moved into when it reaches its build command,
/// from plain `cd` commands. Empty at the repository root.
pub fn build_dir(script: &str) -> String {
    let mut dir: Vec<String> = Vec::new();
    for command in commands(script) {
        if command_platform(&command).is_some() {
            break;
        }
        let mut words = command.split_whitespace();
        if words.next() != Some("cd") {
            continue;
        }
        let Some(to) = words.next() else { continue };
        let to = to.trim_matches(['"', '\'']);
        if to.starts_with('/') || to.starts_with('$') || to.starts_with('~') || to == "-" {
            dir.clear();
            continue;
        }
        for part in to.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    dir.pop();
                }
                part => dir.push(part.to_string()),
            }
        }
    }
    dir.join("/")
}

/// The Gradle command's first build task, split into its module and the
/// task: `:app:bundleRelease` is `("app", "bundleRelease")`.
pub fn gradle_task(script: &str) -> Option<(String, String)> {
    for command in commands(script) {
        let words: Vec<&str> = command.split_whitespace().collect();
        if !gradle_builds(&words) {
            continue;
        }
        for word in words {
            let task = word.rsplit(':').next().unwrap_or(word);
            if (task.starts_with("assemble") || task.starts_with("bundle")) && !task.contains('=') {
                let module = word
                    .trim_start_matches(':')
                    .rsplit_once(':')
                    .map(|(module, _)| module.replace(':', "/"))
                    .unwrap_or_default();
                return Some((module, task.to_string()));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_commands_name_their_platform() {
        for (script, platforms) in [
            ("flutter build appbundle --release", vec![Platform::Android]),
            ("fvm flutter build ipa \\\n  --release", vec![Platform::Ios]),
            (
                "cd android && ./gradlew :app:bundleRelease",
                vec![Platform::Android],
            ),
            ("./gradlew assembleDebugAndroidTest", vec![]),
            ("./gradlew test lint", vec![]),
            ("flutter build web", vec![]),
            ("# flutter build apk\nflutter test", vec![]),
            (
                "flutter build apk\nflutter build ios --no-codesign",
                vec![Platform::Android, Platform::Ios],
            ),
            (
                "xcodebuild -workspace A.xcworkspace -scheme A archive",
                vec![Platform::Ios],
            ),
            ("xcodebuild test -scheme A", vec![]),
            (
                "eas build --platform android --local",
                vec![Platform::Android],
            ),
        ] {
            assert_eq!(build_platforms(script), platforms, "{script}");
        }
    }

    #[test]
    fn a_script_with_blocks_is_not_taken_apart() {
        assert!(units("if [ -f a ]; then\n  b\nfi").is_none());
        let units = units("a \\\n  --b\ncat > f <<EOF\nx\nEOF\nc").unwrap();
        assert_eq!(units, ["a \\\n  --b", "cat > f <<EOF\nx\nEOF", "c"]);
    }

    #[test]
    fn signing_setup_is_recognised() {
        assert_eq!(signing_setup("keychain initialize"), Some(Platform::Ios));
        assert_eq!(
            signing_setup("echo $KEYSTORE | base64 --decode > android/app/upload.jks"),
            Some(Platform::Android)
        );
        assert_eq!(
            signing_setup("cat >> android/key.properties <<EOF\nstorePassword=$A\nEOF"),
            Some(Platform::Android)
        );
        assert_eq!(signing_setup("flutter pub get"), None);
    }

    #[test]
    fn variables_are_renamed_in_every_spelling() {
        let map = |name: &str| match name {
            "CM_BRANCH" => Some("$BRANCH".to_string()),
            "CM_BUILD_DIR" => Some("$(git rev-parse --show-toplevel)".to_string()),
            _ => None,
        };
        assert_eq!(
            map_vars(
                "echo $CM_BRANCH ${CM_BRANCH}x ${CM_BRANCH:-main} \\$CM_BRANCH $OTHER",
                &map
            ),
            "echo $BRANCH ${BRANCH}x ${BRANCH:-main} \\$CM_BRANCH $OTHER"
        );
        assert_eq!(
            map_vars("cd \"$CM_BUILD_DIR/ios\"", &map),
            "cd \"$(git rev-parse --show-toplevel)/ios\""
        );
    }

    #[test]
    fn read_and_set_variables_are_told_apart() {
        let script = "N=$(($LATEST + 1))\nexport A=1\necho $N $TOKEN ${PACKAGE_NAME} $i";
        assert_eq!(
            read_vars(script).into_iter().collect::<Vec<_>>(),
            ["LATEST", "PACKAGE_NAME", "TOKEN"]
        );
        assert!(set_vars(script).contains("N"));
        assert!(set_vars(script).contains("A"));
    }

    #[test]
    fn a_flag_is_taken_out_with_its_line() {
        assert_eq!(
            strip_flag(
                "flutter build ipa --release \\\n  --export-options-plist=/Users/builder/export_options.plist",
                "--export-options-plist"
            ),
            "flutter build ipa --release"
        );
        assert_eq!(
            strip_flag(
                "a --export-options-plist x.plist --b",
                "--export-options-plist"
            ),
            "a --b"
        );
    }

    #[test]
    fn the_gradle_module_and_folder_are_found() {
        assert_eq!(
            build_dir("npm ci\ncd android\n./gradlew bundleRelease"),
            "android"
        );
        assert_eq!(
            build_dir("cd android && ./gradlew bundleRelease"),
            "android"
        );
        assert_eq!(
            gradle_task("./gradlew :mobile:app:bundleProdRelease -Pa=b"),
            Some(("mobile/app".to_string(), "bundleProdRelease".to_string()))
        );
    }
}
