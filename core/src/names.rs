//! The normal form of ENS names, after ENSIP-15. Names that differ on the screen in no visible way get one form, or
//! are refused. `scripts/name-tables.mjs` writes the tables and the test names from the reference library.

use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed};

const EMOJI_STYLE: char = '\u{fe0f}';
const MAX_MARKS: usize = 4;

#[derive(Default)]
struct Tables {
    ignored: Set,
    marks: Set,
    nonspacing: Set,
    valid: Set,
    /// Only in one group, and like no other character.
    unique: Set,
    /// Not at an end, and not next to each other.
    fenced: Set,
    mapped: HashMap<char, Vec<char>>,
    emoji: HashSet<Vec<char>>,
    longest_emoji: usize,
    groups: Vec<Group>,
    /// Groups that have another character of the same look.
    alike: HashMap<char, Vec<usize>>,
}

struct Group {
    characters: Set,
    counts_marks: bool,
}

/// Sorted ranges.
#[derive(Default)]
struct Set(Vec<(u32, u32)>);

impl Set {
    fn read(text: &str) -> Self {
        let mut end = 0;
        let range = |text: &str| {
            let (start, length) = text.split_once('-').unwrap_or((text, "0"));
            let start = end + number(start);
            end = start + number(length);
            (start, end)
        };
        Self(text.split_whitespace().map(range).collect())
    }

    fn has(&self, character: char) -> bool {
        let after = self.0.partition_point(|(start, _)| *start <= character as u32);
        after > 0 && self.0[after - 1].1 >= character as u32
    }
}

fn number(text: &str) -> u32 {
    u32::from_str_radix(text, 16).expect("names.txt has hex numbers")
}

fn numbers(text: &str) -> impl Iterator<Item = Vec<u32>> {
    text.split_whitespace().map(|entry| entry.split('.').map(number).collect())
}

fn characters(codes: &[u32]) -> Vec<char> {
    codes.iter().map(|code| char::from_u32(*code).expect("names.txt has characters")).collect()
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let mut tables = Tables::default();
    for line in include_str!("names.txt").lines() {
        let (kind, rest) = line.split_once(' ').expect("a kind and its values");
        match kind {
            "ignored" => tables.ignored = Set::read(rest),
            "marks" => tables.marks = Set::read(rest),
            "nonspacing" => tables.nonspacing = Set::read(rest),
            "valid" => tables.valid = Set::read(rest),
            "unique" => tables.unique = Set::read(rest),
            "fenced" => tables.fenced = Set::read(rest),
            "mapped" => {
                let entries = numbers(rest).map(|codes| characters(&codes)).map(|to| (to[0], to[1..].to_vec()));
                tables.mapped = entries.collect();
            }
            "emoji" => {
                for emoji in numbers(rest).map(|codes| characters(&codes)) {
                    tables.longest_emoji = tables.longest_emoji.max(emoji.len());
                    tables.emoji.insert(plain(&emoji));
                }
            }
            "alike" => {
                let entry = |codes: Vec<u32>| {
                    (characters(&codes[..1])[0], codes[1..].iter().map(|group| *group as usize).collect())
                };
                tables.alike = numbers(rest).map(entry).collect();
            }
            _ => tables.groups.push(Group { characters: Set::read(rest), counts_marks: kind == "group" }),
        }
    }
    tables
});

/// An emoji without the marks that ask for its colored form. The normal form of a name has none.
fn plain(emoji: &[char]) -> Vec<char> {
    emoji.iter().copied().filter(|character| *character != EMOJI_STYLE).collect()
}

enum Token {
    Emoji(Vec<char>),
    Text(Vec<char>),
}

impl Tables {
    /// The longest emoji at the start, and how many characters it takes.
    fn emoji_at(&self, text: &[char]) -> Option<(Vec<char>, usize)> {
        (1..=text.len().min(self.longest_emoji)).rev().find_map(|length| {
            // The mark is optional, but only where the full form has it.
            let emoji = plain(&text[..length]);
            let is_known = text[0] != EMOJI_STYLE && self.emoji.contains(&emoji);
            is_known.then_some((emoji, length))
        })
    }

    fn tokens(&self, label: &str) -> Option<Vec<Token>> {
        let input: Vec<char> = label.chars().collect();
        let (mut tokens, mut text, mut at) = (vec![], String::new(), 0);
        let end_text = |text: &mut String, tokens: &mut Vec<Token>| {
            if !text.is_empty() {
                let composed = ComposingNormalizerBorrowed::new_nfc().normalize(text).chars().collect();
                tokens.push(Token::Text(composed));
                text.clear();
            }
        };
        while at < input.len() {
            if let Some((emoji, length)) = self.emoji_at(&input[at..]) {
                end_text(&mut text, &mut tokens);
                tokens.push(Token::Emoji(emoji));
                at += length;
                continue;
            }
            let character = input[at];
            if self.valid.has(character) {
                text.push(character);
            } else if let Some(mapped) = self.mapped.get(&character) {
                text.extend(mapped);
            } else if !self.ignored.has(character) {
                return None;
            }
            at += 1;
        }
        end_text(&mut text, &mut tokens);
        Some(tokens)
    }

    fn label(&self, label: &str) -> Option<String> {
        let tokens = self.tokens(label)?;
        let normal: Vec<char> =
            tokens.iter().flat_map(|(Token::Emoji(text) | Token::Text(text))| text).copied().collect();
        // An underscore is valid only at the start.
        if normal.is_empty() || normal.iter().skip_while(|c| **c == '_').any(|c| *c == '_') {
            return None;
        }
        let has_emoji = tokens.iter().any(|token| matches!(token, Token::Emoji(_)));
        if !has_emoji && normal.iter().all(char::is_ascii) {
            // A double hyphen there marks an encoded name.
            return (normal.get(2..4) != Some(&['-', '-'])).then(|| normal.into_iter().collect());
        }
        let texts = || tokens.iter().filter_map(|token| if let Token::Text(text) = token { Some(text) } else { None });
        // A mark at the start of a text would change the look of what is before it.
        if texts().any(|text| self.marks.has(text[0])) {
            return None;
        }
        let text: Vec<char> = texts().flatten().copied().collect();
        if !text.is_empty() {
            let fenced = |character: &char| self.fenced.has(*character);
            let at_end = normal.first().is_some_and(fenced) || normal.last().is_some_and(fenced);
            if at_end || normal.windows(2).any(|pair| pair.iter().all(fenced)) {
                return None;
            }
            let group = self.groups.iter().position(|group| text.iter().all(|c| group.characters.has(*c)))?;
            if self.groups[group].counts_marks && !self.marks_are_readable(&text) {
                return None;
            }
            if self.has_double(&text) {
                return None;
            }
        }
        Some(normal.into_iter().collect())
    }

    /// At most four different marks on one letter.
    fn marks_are_readable(&self, text: &[char]) -> bool {
        let text: String = text.iter().collect();
        let text: Vec<char> = DecomposingNormalizerBorrowed::new_nfd().normalize(&text).chars().collect();
        // The first character cannot be a mark.
        text[1..].split(|character| !self.nonspacing.has(*character)).all(|marks| {
            marks.len() <= MAX_MARKS && marks.iter().enumerate().all(|(at, mark)| !marks[..at].contains(mark))
        })
    }

    /// Whether the whole text could be written with letters of another script, and look the same.
    fn has_double(&self, text: &[char]) -> bool {
        let mut groups: Option<Vec<usize>> = None;
        let mut shared = vec![];
        for character in text {
            if self.unique.has(*character) {
                return false;
            }
            match self.alike.get(character) {
                None => shared.push(*character),
                Some(alike) => {
                    let left = groups.get_or_insert_with(|| alike.clone());
                    left.retain(|group| alike.contains(group));
                    if left.is_empty() {
                        return false;
                    }
                }
            }
        }
        let could_be = |group: &usize| shared.iter().all(|c| self.groups[*group].characters.has(*c));
        groups.is_some_and(|groups| groups.iter().any(could_be))
    }
}

/// The normal form of a name with at least two labels, or `None` if it is not a valid name.
pub(crate) fn normalize(name: &str) -> Option<String> {
    let name = name.trim();
    if name.len() > 1024 || !name.contains('.') {
        return None;
    }
    let labels: Option<Vec<_>> = name.split('.').map(|label| TABLES.label(label)).collect();
    Some(labels?.join(".")).filter(|name| name.len() <= 255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_get_the_form_of_the_reference_library() {
        let names: Vec<(String, Option<String>)> =
            serde_json::from_str(include_str!("../tests/fixtures/ens-names.json")).unwrap();
        assert!(names.iter().filter(|(_, normal)| normal.is_some()).count() > 1000);
        let wrong: Vec<_> = names.iter().filter(|(name, normal)| TABLES.label(name) != *normal).collect();
        assert!(wrong.is_empty(), "{} wrong: {:?}", wrong.len(), &wrong[..wrong.len().min(9)]);
    }

    #[test]
    fn names_that_can_imitate_others_are_refused() {
        assert_eq!(normalize(" Vitalik.ETH "), Some("vitalik.eth".into()));
        assert_eq!(normalize("_pay.my-shop.eth"), Some("_pay.my-shop.eth".into()));
        for bad in ["vitаlik.eth", "xn--a.eth", "a..eth", ".eth", "eth", "a b.eth", "a_b.eth"] {
            assert_eq!(normalize(bad), None, "{bad}");
        }
    }
}
