//! One small search for commands, tools, API operations and guides, so
//! `oore find` and the MCP `find` tool rank the same way.

/// What a search reads of one entry.
#[derive(Debug, Default)]
pub struct Text {
    name: Vec<String>,
    about: Vec<String>,
    more: Vec<String>,
}

impl Text {
    /// `name` counts most, `more` least.
    pub fn new(name: &str, about: &str, more: &str) -> Self {
        Self {
            name: words(name),
            about: words(about),
            more: words(more),
        }
    }

    fn weight_of(&self, word: &str) -> f64 {
        let has = |words: &[String]| words.iter().any(|candidate| candidate == word);
        if has(&self.name) {
            6.0
        } else if has(&self.about) {
            3.0
        } else if has(&self.more) {
            1.0
        } else {
            0.0
        }
    }
}

/// Words that say nothing about what is looked for.
const NOISE: &[&str] = &[
    "the", "an", "of", "to", "in", "is", "it", "on", "my", "for", "and", "or", "how", "do", "does",
    "did", "can", "with", "what", "which", "are", "me", "we", "our", "us", "this", "that", "from",
    "want", "need", "there", "be", "oore", "should", "would", "please", "their", "its", "at", "by",
    "have", "has", "when", "where", "why", "into", "all", "some", "every", "up",
];

/// What people say, and the words Oore uses for it. Both sides are stems.
const ALSO: &[(&str, &[&str])] = &[
    ("account", &["credential"]),
    ("androidmanifest", &["android"]),
    ("apk", &["artifact", "install"]),
    ("appstore", &["store", "app"]),
    ("attach", &["connect"]),
    ("available", &["runtime"]),
    ("back", &["backup"]),
    ("beta", &["tester"]),
    ("broke", &["fail", "diagnose"]),
    ("certificate", &["sign", "p12"]),
    ("change", &["update", "set"]),
    ("channel", &["notification"]),
    ("cert", &["sign", "p12"]),
    ("clean", &["purge", "retention"]),
    ("colleague", &["user", "invite"]),
    ("connect", &["connection", "integration"]),
    ("crashlytic", &["firebase"]),
    ("deploy", &["release", "promote"]),
    ("discard", &["delete"]),
    ("disconnect", &["delete", "connection"]),
    ("download", &["artifact"]),
    ("edit", &["update"]),
    ("email", &["notification"]),
    ("env", &["environment", "secret"]),
    ("expire", &["expiring"]),
    ("fix", &["diagnose"]),
    ("gitlab", &["integration", "repository"]),
    ("github", &["integration", "repository"]),
    ("history", &["audit", "event"]),
    ("ipa", &["artifact", "install"]),
    ("kill", &["cancel"]),
    ("keystore", &["sign", "android"]),
    ("link", &["repository"]),
    ("machine", &["runner"]),
    ("password", &["secret"]),
    ("permission", &["role", "member", "ability"]),
    ("person", &["user"]),
    ("phone", &["device", "install"]),
    ("play", &["google"]),
    ("playstore", &["google", "play"]),
    ("profile", &["sign"]),
    ("provisioning", &["sign", "ios"]),
    ("publish", &["release", "store"]),
    ("remove", &["delete"]),
    ("rename", &["update"]),
    ("repo", &["repository"]),
    ("restart", &["rerun"]),
    ("rollback", &["halt"]),
    ("schedule", &["cron", "trigger"]),
    ("send", &["share"]),
    ("ship", &["release", "promote", "store"]),
    ("slack", &["notification"]),
    ("stop", &["cancel", "halt"]),
    ("submit", &["store", "release"]),
    ("teammate", &["user", "invite"]),
    ("team", &["user", "member"]),
    ("trigger", &["run"]),
    ("undo", &["delete", "halt"]),
    ("upgrade", &["update", "runtime"]),
    ("upload", &["store", "release"]),
    ("variable", &["secret", "environment"]),
    ("webhook", &["notification"]),
    ("who", &["user", "actor"]),
    ("workflow", &["pipeline"]),
    ("yaml", &["pipeline", "file"]),
];

/// The stem of a word: "secrets", "signing" and "signed" find "secret" and
/// "sign". The API calls an app a project, and "add" and "new" say "create".
fn stem(word: &str) -> String {
    let word = word.to_lowercase();
    let cut = |end: &str, keep: usize| word.strip_suffix(end).filter(|stem| stem.len() >= keep);
    let stem = match () {
        () if word.ends_with("ss") || word == "ios" => word.clone(),
        () if cut("ies", 3).is_some() => format!("{}y", cut("ies", 3).unwrap_or_default()),
        () => cut("ing", 3)
            .or_else(|| cut("ed", 3))
            .or_else(|| cut("s", 3))
            .unwrap_or(&word)
            .to_string(),
    };
    // "running" leaves "runn", and "releasing" leaves "releas".
    let mut letters = stem.chars().rev();
    let doubled = letters.next().is_some_and(|last| {
        !matches!(last, 's' | 'l' | 'e' | 'o') && letters.next() == Some(last) && stem.len() > 3
    });
    let stem = if doubled {
        &stem[..stem.len() - 1]
    } else {
        stem.strip_suffix('e')
            .filter(|s| s.len() > 3)
            .unwrap_or(&stem)
    };
    match stem {
        "app" | "apps" => "project",
        "people" => "person",
        "add" | "new" | "make" | "mak" => "creat",
        stem => stem,
    }
    .to_string()
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 1)
        .map(stem)
        .collect()
}

/// How much more a guide counts than one step it describes.
pub const GUIDE: f64 = 1.5;

/// The entries that fit `question`, best first, by their place in `texts`. A
/// word that many entries have says little, and a word that only means the
/// same counts for less than the word itself. `weight` sets how much an entry
/// counts next to the others.
pub fn rank(question: &str, texts: &[Text], weight: impl Fn(usize) -> f64) -> Vec<usize> {
    let mut asked: Vec<(String, f64)> = Vec::new();
    for word in question
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 1)
        .filter(|word| !NOISE.contains(&word.to_lowercase().as_str()) || is_who(word))
    {
        let word = stem(word);
        for (_, same) in ALSO.iter().filter(|(said, _)| stem(said) == word) {
            asked.extend(same.iter().map(|same| (stem(same), 0.6)));
        }
        // "Who did it" is a question for the audit log.
        if word == "who" {
            asked.push(("audit".into(), 1.5));
        }
        asked.push((word, 1.0));
    }
    // The strongest reason to look for a word counts, once.
    asked.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)));
    asked.dedup_by(|a, b| a.0 == b.0);

    let mut scores = vec![0.0; texts.len()];
    for (word, strength) in &asked {
        let weights: Vec<f64> = texts.iter().map(|text| text.weight_of(word)).collect();
        let having = weights.iter().filter(|weight| **weight > 0.0).count();
        let rare = (texts.len() as f64 / having.max(1) as f64).ln();
        for (score, weight) in scores.iter_mut().zip(weights) {
            *score += rare * strength * weight;
        }
    }
    let mut ranked: Vec<(usize, f64)> = scores
        .into_iter()
        .enumerate()
        .filter(|(_, score)| *score > 0.0)
        .map(|(index, score)| {
            // A long name matches more by chance.
            let length = texts[index].name.len().max(1) as f64;
            (index, weight(index) * score / (1.0 + length / 20.0))
        })
        .collect();
    // Stable, so equal scores keep the caller's order.
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    ranked.into_iter().map(|(index, _)| index).collect()
}

fn is_who(word: &str) -> bool {
    word.eq_ignore_ascii_case("who")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_meet_in_their_stem() {
        for (one, other) in [
            ("signing", "signed"),
            ("secrets", "secret"),
            ("identities", "identity"),
            ("running", "run"),
            ("releasing", "release"),
            ("apps", "project"),
            ("installed", "installs"),
        ] {
            assert_eq!(stem(one), stem(other), "{one} {other}");
        }
        assert_eq!(stem("ios"), "ios");
        assert_eq!(stem("access"), "access");
    }

    #[test]
    fn a_word_in_the_name_beats_one_in_the_text() {
        let texts = [
            Text::new("update_user", "Change a role", "secret"),
            Text::new("create_secret", "Create a secret", ""),
            Text::new("list_builds", "List builds", ""),
        ];
        let ranked = rank("how do I add a password", &texts, |_| 1.0);
        assert_eq!(ranked, [1, 0]);
        assert!(rank("zzzz", &texts, |_| 1.0).is_empty());
    }
}
