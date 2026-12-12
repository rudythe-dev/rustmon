use std::{collections::HashMap, path::Path};

pub fn contains_glob(value: &str) -> bool {
    value.contains(['*', '?', '[', '{'])
        || ["@(", "+(", "!("].iter().any(|group| value.contains(group))
        || (!cfg!(windows) && value.contains('\\'))
}

pub struct Pattern {
    anchored: bool,
    segments: Vec<Segment>,
}

enum Segment {
    Recursive,
    Plain(String),
    Glob(Vec<Token>),
}

enum Token {
    Any,
    Star,
    Literal(char),
    Group {
        operator: char,
        alternatives: Vec<Vec<Token>>,
    },
    Class {
        negated: bool,
        members: Vec<ClassMember>,
    },
}

enum ClassMember {
    Range(char, char),
    Posix(Posix),
}

#[derive(Clone, Copy)]
enum Posix {
    Alnum,
    Alpha,
    Ascii,
    Blank,
    Control,
    Digit,
    Graph,
    Lower,
    Print,
    Punct,
    Space,
    Upper,
    Word,
    HexDigit,
}

impl Posix {
    fn parse(name: &[char]) -> Option<Self> {
        Some(match name.iter().collect::<String>().as_str() {
            "alnum" => Self::Alnum,
            "alpha" => Self::Alpha,
            "ascii" => Self::Ascii,
            "blank" => Self::Blank,
            "cntrl" => Self::Control,
            "digit" => Self::Digit,
            "graph" => Self::Graph,
            "lower" => Self::Lower,
            "print" => Self::Print,
            "punct" => Self::Punct,
            "space" => Self::Space,
            "upper" => Self::Upper,
            "word" => Self::Word,
            "xdigit" => Self::HexDigit,
            _ => return None,
        })
    }

    fn matches(self, character: char) -> bool {
        match self {
            Self::Alnum => character.is_alphanumeric(),
            Self::Alpha => character.is_alphabetic(),
            Self::Ascii => character.is_ascii(),
            Self::Blank => matches!(
                character,
                ' ' | '\t' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                    ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
            ),
            Self::Control => character.is_control(),
            Self::Digit => character.is_numeric(),
            Self::Graph => !character.is_whitespace() && !character.is_control(),
            Self::Lower => character.is_lowercase(),
            Self::Print => !character.is_control(),
            Self::Punct => {
                character.is_ascii_punctuation()
                    || matches!(character, '\u{2000}'..='\u{206f}' | '\u{3001}'..='\u{3030}')
                        && !character.is_whitespace()
            }
            Self::Space => character.is_whitespace(),
            Self::Upper => character.is_uppercase(),
            Self::Word => character.is_alphanumeric() || character == '_',
            Self::HexDigit => character.is_ascii_hexdigit(),
        }
    }
}

impl ClassMember {
    fn matches(&self, character: char) -> bool {
        match self {
            Self::Range(first, last) => (*first..=*last).contains(&character),
            Self::Posix(class) => class.matches(character),
        }
    }
}

impl Pattern {
    pub fn expand(input: &str) -> Result<Vec<Self>, String> {
        let input = if cfg!(windows) {
            normalize_windows_pattern(input)
        } else {
            input.to_owned()
        };
        let mut pending = vec![input.trim_end_matches('/').to_owned()];
        let mut expanded = Vec::new();
        while let Some(pattern) = pending.pop() {
            if let Some((start, end, options)) = alternatives(&pattern) {
                if pending.len() + expanded.len() + options.len() > 256 {
                    return Err(format!("too many alternatives in glob {input:?}"));
                }
                pending.extend(options.into_iter().map(|option| {
                    format!("{}{}{}", &pattern[..start], option, &pattern[end + 1..])
                }));
                continue;
            }
            expanded.push(Self {
                anchored: pattern.starts_with('/')
                    || (cfg!(windows) && pattern.as_bytes().get(1) == Some(&b':')),
                segments: pattern
                    .trim_start_matches('/')
                    .split('/')
                    .map(|segment| {
                        if segment == "**" {
                            Segment::Recursive
                        } else if contains_glob(segment) {
                            Segment::Glob(tokens(segment))
                        } else {
                            Segment::Plain(segment.into())
                        }
                    })
                    .collect(),
            });
        }
        Ok(expanded)
    }

    pub fn names_file(&self, path: &Path) -> bool {
        matches!(self.segments.last(), Some(Segment::Plain(name)) if
            path.file_name().is_some_and(|file| platform_path(&file.to_string_lossy()) == *name))
    }

    pub fn matches(&self, path: &Path, anywhere: bool, directory: bool) -> bool {
        let path = platform_path(&path.to_string_lossy());
        let path: Vec<_> = path.trim_start_matches('/').split('/').collect();
        let final_recursive = matches!(self.segments.last(), Some(Segment::Recursive));
        if final_recursive && !directory {
            // Globstars at the end may consume zero components for directory pruning.
            // A file named like the parent itself still needs to match the full path.
            return self.matches_components(&path, anywhere, true);
        }
        self.matches_components(&path, anywhere, false)
    }

    fn matches_components(&self, path: &[&str], anywhere: bool, trailing_content: bool) -> bool {
        let mut previous = vec![anywhere && !self.anchored; path.len() + 1];
        previous[0] = true;
        for (index, segment) in self.segments.iter().enumerate() {
            let mut next = vec![false; path.len() + 1];
            match segment {
                Segment::Recursive => {
                    let require_one = trailing_content && index + 1 == self.segments.len();
                    next[0] = previous[0] && !require_one;
                    for i in 1..=path.len() {
                        next[i] = next[i - 1] || previous[i - 1] || (!require_one && previous[i]);
                    }
                }
                _ => {
                    for (index, component) in path.iter().enumerate() {
                        next[index + 1] = previous[index] && segment.matches(component);
                    }
                }
            }
            previous = next;
        }
        previous[path.len()]
    }
}

impl Segment {
    fn matches(&self, value: &str) -> bool {
        match self {
            Segment::Plain(text) => text == value,
            Segment::Recursive => unreachable!(),
            Segment::Glob(tokens) => {
                let value: Vec<_> = value.chars().collect();
                matches_prefixes(tokens, &value, &mut HashMap::new())[value.len()]
            }
        }
    }
}

type PrefixCache = HashMap<(usize, usize, usize, usize), Vec<bool>>;

fn matches_prefixes(tokens: &[Token], value: &[char], cache: &mut PrefixCache) -> Vec<bool> {
    let mut previous = vec![false; value.len() + 1];
    previous[0] = true;
    for token in tokens {
        let mut next = vec![false; value.len() + 1];
        match token {
            Token::Group {
                operator,
                alternatives,
            } => {
                let repeat = matches!(operator, '*' | '+');
                let optional = matches!(operator, '*' | '?');
                for start in 0..=value.len() {
                    if !previous[start] && !(repeat && next[start]) {
                        continue;
                    }
                    let remainder = &value[start..];
                    let mut matched = vec![false; remainder.len() + 1];
                    for choices in alternatives {
                        let key = (
                            choices.as_ptr() as usize,
                            choices.len(),
                            remainder.as_ptr() as usize,
                            remainder.len(),
                        );
                        if !cache.contains_key(&key) {
                            let prefixes = matches_prefixes(choices, remainder, cache);
                            cache.insert(key, prefixes);
                        }
                        for (hit, option) in matched.iter_mut().zip(&cache[&key]) {
                            *hit |= *option;
                        }
                    }
                    for (length, hit) in matched.into_iter().enumerate() {
                        let allowed = if *operator == '!' { !hit } else { hit };
                        if allowed || (length == 0 && optional) {
                            next[start + length] = true;
                        }
                    }
                }
            }
            _ => {
                next[0] = matches!(token, Token::Star) && previous[0];
                for (index, &character) in value.iter().enumerate() {
                    next[index + 1] = match token {
                        Token::Star => previous[index + 1] || next[index],
                        Token::Any => previous[index],
                        Token::Literal(literal) => previous[index] && *literal == character,
                        Token::Class { negated, members } => {
                            previous[index]
                                && (*negated != members.iter().any(|item| item.matches(character)))
                        }
                        Token::Group { .. } => unreachable!(),
                    };
                }
            }
        }
        previous = next;
    }
    previous
}

fn normalize_windows_pattern(value: &str) -> String {
    // A backslash before a glob character is an escape and stays; any other
    // backslash is a path separator. Replacing escapes too would turn a
    // pattern like `file\*.js` into `file/*.js`.
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\\' {
            match chars.peek() {
                Some(next) if "*?[]{}\\".contains(*next) => result.push(character),
                _ => result.push('/'),
            }
        } else {
            result.push(character);
        }
    }
    result
}

fn platform_path(value: &str) -> String {
    // Only the separator is normalized. Matching stays case-sensitive on
    // every platform, like nodemon's micromatch rules.
    if cfg!(windows) {
        value.replace('\\', "/")
    } else {
        value.to_owned()
    }
}

fn tokens(pattern: &str) -> Vec<Token> {
    let characters: Vec<_> = pattern.chars().collect();
    tokenize(&characters, 0)
}

fn tokenize(mut remaining: &[char], depth: usize) -> Vec<Token> {
    let mut result = Vec::new();
    while let Some((&character, rest)) = remaining.split_first() {
        remaining = rest;
        let token = match character {
            operator @ ('?' | '*' | '+' | '@' | '!') if depth < 8 && rest.first() == Some(&'(') => {
                if let Some((len, choices)) = group(&rest[1..]) {
                    remaining = &rest[len + 2..];
                    Token::Group {
                        operator,
                        alternatives: choices
                            .into_iter()
                            .map(|choice| tokenize(choice, depth + 1))
                            .collect(),
                    }
                } else {
                    single_token(operator)
                }
            }
            '\\' if !rest.is_empty() => {
                remaining = &rest[1..];
                Token::Literal(rest[0])
            }
            '*' => Token::Star,
            '?' => Token::Any,
            '[' => {
                if let Some((length, class)) = character_class(rest) {
                    remaining = &rest[length..];
                    class
                } else {
                    Token::Literal(character)
                }
            }
            _ => Token::Literal(character),
        };
        result.push(token);
    }
    result
}

fn character_class(input: &[char]) -> Option<(usize, Token)> {
    let negated = matches!(input.first(), Some('!' | '^'));
    let mut remaining = &input[usize::from(negated)..];
    let mut members = Vec::new();
    while let Some((&character, tail)) = remaining.split_first() {
        if character == ']' && !members.is_empty() {
            return Some((input.len() - tail.len(), Token::Class { negated, members }));
        }
        if let ['[', ':', rest @ ..] = remaining
            && let Some(end) = rest.windows(2).position(|pair| pair == [':', ']'])
            && let Some(class) = Posix::parse(&rest[..end])
        {
            members.push(ClassMember::Posix(class));
            remaining = &rest[end + 2..];
            continue;
        }
        let (first, rest) = class_character(remaining)?;
        if let ['-', last, ..] = rest
            && *last != ']'
        {
            let (last, rest) = class_character(&rest[1..])?;
            members.push(ClassMember::Range(first, last));
            remaining = rest;
        } else {
            members.push(ClassMember::Range(first, first));
            remaining = rest;
        }
    }
    None
}

fn class_character(input: &[char]) -> Option<(char, &[char])> {
    match input {
        ['\\', escaped, rest @ ..] => Some((*escaped, rest)),
        [character, rest @ ..] => Some((*character, rest)),
        [] => None,
    }
}

fn single_token(character: char) -> Token {
    match character {
        '*' => Token::Star,
        '?' => Token::Any,
        _ => Token::Literal(character),
    }
}

fn group(input: &[char]) -> Option<(usize, Vec<&[char]>)> {
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut start = 0;
    let mut escaped = false;
    let mut class = false;
    for (index, &character) in input.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '[' => class = true,
            ']' => class = false,
            _ if class => {}
            '(' => depth += 1,
            ')' if depth == 0 => {
                parts.push(&input[start..index]);
                return Some((index, parts));
            }
            ')' => depth -= 1,
            '|' if depth == 0 => {
                parts.push(&input[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    None
}

fn alternatives(input: &str) -> Option<(usize, usize, Vec<String>)> {
    let mut braces = Vec::new();
    let mut escaped = false;
    for (index, character) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '{' => braces.push((index, Vec::new())),
            ',' => {
                if let Some((_, commas)) = braces.last_mut() {
                    commas.push(index);
                }
            }
            '}' => {
                if let Some((start, commas)) = braces.pop() {
                    if let Some((_, _)) = commas.split_first() {
                        let mut from = start + 1;
                        let mut options = Vec::new();
                        for to in commas.into_iter().chain([index]) {
                            options.push(input[from..to].to_owned());
                            from = to + 1;
                        }
                        return Some((start, index, options));
                    }
                    if let Some(options) = range(&input[start + 1..index]) {
                        return Some((start, index, options));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn range(text: &str) -> Option<Vec<String>> {
    let mut parts = text.split("..");
    let from = parts.next()?;
    let to = parts.next()?;
    let step = parts
        .next()
        .map_or(Some(1), |step| step.parse::<i64>().ok())
        .and_then(i64::checked_abs)?
        .max(1);
    if parts.next().is_some() {
        return None;
    }
    let (first, last, letters) =
        if let (Ok(first), Ok(last)) = (from.parse::<i64>(), to.parse::<i64>()) {
            (first, last, false)
        } else {
            let single_letter = |text: &str| {
                (text.len() == 1 && text.as_bytes()[0].is_ascii_alphabetic())
                    .then(|| i64::from(text.as_bytes()[0]))
            };
            (single_letter(from)?, single_letter(to)?, true)
        };
    let width = if [from, to].iter().any(|number| {
        let digits = number.trim_start_matches('-');
        digits.len() > 1 && digits.starts_with('0')
    }) {
        from.len().max(to.len())
    } else {
        0
    };
    let mut values = Vec::new();
    let step = if first <= last { step } else { -step };
    let mut current = first;
    while (if step > 0 {
        current <= last
    } else {
        current >= last
    }) && values.len() <= 256
    {
        if letters {
            values.push(char::from(current as u8).to_string());
        } else {
            values.push(format!("{current:0width$}"));
        }
        let Some(next) = current.checked_add(step) else {
            break;
        };
        current = next;
    }
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_ignores_apply_at_any_depth() {
        let patterns = Pattern::expand("**/node_modules/**").unwrap();
        let pattern = &patterns[0];
        assert!(pattern.matches(Path::new("/app/lib/node_modules"), true, true));
        assert!(pattern.matches(Path::new("/app/node_modules/pkg/index.js"), true, false));
        assert!(!pattern.matches(Path::new("/app/node_modules"), true, false));
        assert!(!pattern.matches(Path::new("/app/lib/node_modules.js"), true, false));
    }

    #[test]
    fn glob_groups_and_ranges_match_file_names() {
        let patterns = Pattern::expand("**/file{01..05..2}.@(js|json)").unwrap();
        let matches = |path| {
            patterns
                .iter()
                .any(|pattern| pattern.matches(Path::new(path), false, false))
        };
        assert!(matches("/app/src/file03.json"));
        assert!(matches("/app/src/file05.js"));
        assert!(!matches("/app/src/file02.js"));
        assert!(!matches("/app/src/file05.ts"));
        let ignored = Pattern::expand("**/!(*.spec).js").unwrap();
        assert!(ignored[0].matches(Path::new("/app/main.js"), false, false));
        assert!(!ignored[0].matches(Path::new("/app/main.spec.js"), false, false));
    }

    #[test]
    fn posix_character_classes_match_in_brackets() {
        let patterns = Pattern::expand("**/test[[:digit:]x].[![:space:]]").unwrap();
        let pattern = &patterns[0];
        assert!(!pattern.matches(Path::new("/app/test3.js"), false, false));
        assert!(pattern.matches(Path::new("/app/test3.j"), false, false));
        assert!(pattern.matches(Path::new("/app/testx.j"), false, false));
        assert!(!pattern.matches(Path::new("/app/testx. "), false, false));
        assert!(!pattern.matches(Path::new("/app/testu.j"), false, false));
    }

    #[test]
    fn glob_corpus_matches_minimatch() {
        // Corpus generated against minimatch with { dot: true }, the matcher
        // and options nodemon uses for watch/ignore rules
        // (lib/monitor/match.js). Regenerate with test/glob-corpus.json
        // cases fed through minimatch if the corpus ever changes.
        let corpus: serde_json::Value =
            serde_json::from_str(include_str!("../../test/glob-corpus.json")).unwrap();
        let cases = corpus.as_array().unwrap();
        assert!(cases.len() >= 130, "corpus shrank: {}", cases.len());
        // Documented divergences from minimatch:
        // - "!(*.spec).js": minimatch reads a leading "!" as whole-pattern
        //   negation; rustmon (like micromatch/chokidar) reads it as extglob
        //   negation. Nodemon itself strips a leading "!" from watch rules
        //   before matching, so the extglob reading is the useful one here.
        let exceptions = [("!(*.spec).js", "main.spec.js")];
        let mut failures = Vec::new();
        for case in cases {
            let pattern = case["pattern"].as_str().unwrap();
            let path = case["path"].as_str().unwrap();
            let anywhere = case["anywhere"].as_bool().unwrap();
            let expected = case["expected"].as_bool().unwrap();
            if exceptions.contains(&(pattern, path)) {
                continue;
            }
            let patterns = Pattern::expand(pattern).unwrap();
            let actual = patterns
                .iter()
                .any(|candidate| candidate.matches(Path::new(path), anywhere, false));
            if actual != expected {
                failures.push(format!(
                    "{pattern:?} vs {path:?} (anywhere={anywhere}): expected {expected}, got {actual}"
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "glob corpus failures:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn anchored_globs_handle_braces_ranges_and_recursive_directories() {
        let patterns = Pattern::expand("/app/src/**/module[0-9].{js,json}").unwrap();
        let matches = |path| {
            patterns
                .iter()
                .any(|pattern| pattern.matches(Path::new(path), false, false))
        };
        assert!(matches("/app/src/module1.js"));
        assert!(matches("/app/src/one/two/module2.json"));
        assert!(!matches("/other/app/src/module1.js"));
        assert!(!matches("/app/src/modulea.js"));
    }

    #[test]
    fn windows_pattern_normalization_keeps_escapes() {
        assert_eq!(normalize_windows_pattern(r"file\*.js"), r"file\*.js");
        assert_eq!(normalize_windows_pattern(r"\[abc].js"), r"\[abc].js");
        assert_eq!(
            normalize_windows_pattern(r"src\app\file.js"),
            "src/app/file.js"
        );
        assert_eq!(
            normalize_windows_pattern(r"C:\app\file.js"),
            "C:/app/file.js"
        );
    }
}
