//! Pseudonymization on the way to remote models (src/core/protection/pseudonymize.ts,
//! docs/PROTECTION-LEVELS.md C6c). Names, addresses, IBANs, phone numbers,
//! e-mail addresses, dates of birth and identifiers are replaced by stable
//! placeholders (`[PERSON_1]`, `[IBAN_1]`) before a request leaves, and the
//! placeholders in the answer are translated back. Each session keeps its
//! own mapping ([`pseudonyms_of`]).
//!
//! The detector is pattern-based and tuned to German formats; it errs on
//! the side of replacing. JavaScript's `\d` is ASCII, so the patterns use
//! `[0-9]`; offsets are byte offsets of the same string.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use fancy_regex::{Captures, Regex};

/// `PseudonymKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Person,
    Email,
    Phone,
    Iban,
    Address,
    Place,
    Date,
    Id,
    /// An organisation, as a model found it: no pattern knows one.
    Org,
    /// Anything else a model found that identifies someone.
    Other,
}

impl Kind {
    /// The kind a placeholder's name stands for; anything unknown is
    /// [`Kind::Other`].
    #[must_use]
    pub fn named(name: &str) -> Self {
        match name.trim().to_ascii_uppercase().as_str() {
            "PERSON" => Self::Person,
            "EMAIL" => Self::Email,
            "PHONE" => Self::Phone,
            "IBAN" => Self::Iban,
            "ADDRESS" => Self::Address,
            "PLACE" => Self::Place,
            "DATE" => Self::Date,
            "ID" => Self::Id,
            "ORG" => Self::Org,
            _ => Self::Other,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Person => "PERSON",
            Self::Email => "EMAIL",
            Self::Phone => "PHONE",
            Self::Iban => "IBAN",
            Self::Address => "ADDRESS",
            Self::Place => "PLACE",
            Self::Date => "DATE",
            Self::Id => "ID",
            Self::Org => "ORG",
            Self::Other => "OTHER",
        }
    }
}

/// A detected value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
    pub value: String,
}

/// german-names.ts `GERMAN_FIRST_NAMES`.
const FIRST_NAMES: &str = "
adam adrian agnes alexander alexandra alfred ali alice alina alma amelie andrea andreas
angelika anja anke anna annette anton antonia armin arne astrid axel barbara beate ben
benedikt benjamin bernd bernhard bettina bianca birgit björn brigitte burkhard carina
carla carl carolin caroline charlotte christa christian christiane christina christine
christoph christopher claudia clemens cornelia daniel daniela david denise dennis detlef
diana dieter dirk dominik doris dorothea edith elena elias elif elisabeth ella elke ellen
emil emilia emily emma erik erika ernst esther eva fabian felix finn florian frank franz
franziska frederik frieda friedrich fritz gabriele georg gerda gerhard gisela greta
gregor gudrun guido günter günther hanna hannah hannelore hans harald heike heinz helene
helga helmut hendrik henning henry herbert hermann hilde holger horst hugo ida ilse ina
inge ingeborg ingo ingrid irene iris isabel isabella jakob jan jana janina jannik jasmin
jens jessica joachim jochen johann johanna johannes jonas jonathan josef julia julian
juliane jürgen justus karin karl karla karolina katharina kathrin katja katrin kerstin
kevin kim klara klaus konrad kristina lara larissa lars laura lea lena leni leo leon
leonie liam lina linda lisa lotta louis louisa luca lucas lukas luisa luise lutz maja
manfred manuel manuela marc marcel marco margarete maria marie marina mario marion marius
mark markus marlene martha martin martina mathias matthias max maximilian maya melanie
mia michael michaela milan mila mira mohammed monika moritz nadine natalie nicole niklas
nico nicolas nils nina noah nora norbert olaf olga oliver otto patricia patrick paul
paula peter petra philipp pia rainer ralf ralph regina reinhard renate rene robert roland
rolf rosemarie ruth sabine sabrina sandra sara sarah sascha sebastian silke simon simone
sofia sophia sophie stefan stefanie steffen stephan susanne svenja sven sylvia tanja theo
thomas thorsten tim timo tobias tom torsten ulla ulrich ulrike ursula ute uwe valentin
vanessa vera verena viktor viktoria walter werner wilhelm wolfgang yvonne zoe
";

static FIRST: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| FIRST_NAMES.split_whitespace().collect());

/// `NOT_A_PLACE`.
const NOT_A_PLACE: &[&str] = &[
    "euro",
    "eur",
    "dollar",
    "franken",
    "pfund",
    "stück",
    "mal",
    "tage",
    "wochen",
    "jahre",
    "monate",
    "stunden",
    "minuten",
    "kunden",
    "einheiten",
    "seiten",
    "zeichen",
    "punkte",
    "mitarbeiter",
    "menschen",
    "personen",
    "besucher",
    "einwohner",
    "nutzer",
    "mitglieder",
    "kilometer",
    "meter",
    "liter",
    "kilo",
    "tonnen",
    "dateien",
    "zeilen",
    "aufrufe",
    "downloads",
    "exemplare",
    "artikel",
    "fälle",
];
/// `NOT_A_STREET`.
const NOT_A_STREET: &[&str] = &[
    "januar",
    "februar",
    "märz",
    "april",
    "mai",
    "juni",
    "juli",
    "august",
    "september",
    "oktober",
    "november",
    "dezember",
    "montag",
    "dienstag",
    "mittwoch",
    "donnerstag",
    "freitag",
    "samstag",
    "sonntag",
    "jahr",
    "jahre",
    "monat",
    "quartal",
    "glück",
    "ende",
    "anfang",
    "moment",
    "wochenende",
    "abend",
    "morgen",
    "mittag",
    "schluss",
    "beispiel",
    "vergleich",
    "durchschnitt",
];
/// `NOT_A_SURNAME`.
const NOT_A_SURNAME: &[&str] = &[
    "am", "im", "und", "oder", "der", "die", "das", "den", "dem", "des", "ein", "eine", "hat",
    "ist", "war", "wird", "sagt", "schreibt", "mit", "von", "für", "aus", "bei", "nach", "zum",
    "zur", "the", "and",
];

fn is_first_name(word: &str) -> bool {
    FIRST.contains(
        word.split('-')
            .next()
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
    )
}

fn listed(list: &[&str], word: &str) -> bool {
    list.contains(&word.to_lowercase().as_str())
}

/// `validIban`: the mod-97 check (ISO 13616).
#[must_use]
pub fn valid_iban(raw: &str) -> bool {
    let iban: String = raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_uppercase();
    let b = iban.as_bytes();
    let shape = b.len() >= 15
        && b.len() <= 34
        && b[..2].iter().all(u8::is_ascii_uppercase)
        && b[2..4].iter().all(u8::is_ascii_digit)
        && b[4..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    if !shape || (iban.starts_with("DE") && b.len() != 22) {
        return false;
    }
    let mut rest = 0_u32;
    for c in b[4..].iter().chain(&b[..4]) {
        let digits = if c.is_ascii_digit() {
            u32::from(c - b'0').to_string()
        } else {
            (u32::from(*c) - 55).to_string()
        };
        for d in digits.bytes() {
            rest = (rest * 10 + u32::from(d - b'0')) % 97;
        }
    }
    rest == 1
}

type Accept = fn(&str, &Captures<'_, str>) -> bool;

struct Detector {
    kind: Kind,
    re: Regex,
    group: Option<usize>,
    accept: Option<Accept>,
}

const B: &str = r"(?<![\p{L}\p{N}])";
const E: &str = r"(?![\p{L}\p{N}])";
const WORD: &str = r"\p{Lu}\p{Ll}+";

#[allow(clippy::too_many_lines)] // Node's detector table, in its order
fn detectors() -> Vec<Detector> {
    let name = format!("{WORD}(?:-{WORD})?");
    let street_words = format!("{WORD}(?:[- ]{WORD}){{0,3}}");
    let suffix = r"Straße|Strasse|Str\.|Weg|Gasse|Platz|Allee|Ring|Damm|Ufer|Chaussee|Steig|Pfad";
    let suffix_lower =
        r"straße|strasse|str\.|weg|gasse|platz|allee|ring|damm|ufer|chaussee|steig|pfad|stieg";
    let d = |kind, re: &str, group, accept| Detector {
        kind,
        // ponytail: the patterns are constants; a broken one fails the first
        // detection's test, never silently.
        re: Regex::new(re).unwrap_or_else(|e| unreachable!("pseudonymizer pattern: {e}")),
        group,
        accept,
    };
    vec![
        d(
            Kind::Email,
            r"[\p{L}\p{N}._%+-]+@[\p{L}\p{N}-]+(?:\.[\p{L}\p{N}-]+)*\.\p{L}{2,}",
            None,
            None,
        ),
        d(
            Kind::Iban,
            r"(?<![\p{L}\p{N}])[A-Z]{2}[0-9]{2}(?:[ ]?[A-Z0-9]{4}){2,7}(?:[ ]?[A-Z0-9]{1,3})?(?![\p{L}\p{N}])",
            None,
            Some(|v, _| valid_iban(v)),
        ),
        d(
            Kind::Id,
            r"(?<![\p{L}\p{N}])(?:Kunden(?:nummer|-?Nr\.?)|Kd\.?-?Nr\.?|Patienten(?:nummer|-?ID|-?Nr\.?)|Pat\.?-?Nr\.?|Versicherten(?:nummer|-?Nr\.?)|Versicherungs(?:nummer|-?Nr\.?)|Vers\.?-?Nr\.?|Mitglieds(?:nummer|-?Nr\.?)|Akten(?:zeichen|-?Nr\.?)|Az\.|Steuer-?(?:ID|Nr\.?|nummer|Identifikationsnummer)|Personalnummer|Vertragsnummer|[Cc]ustomer (?:ID|[Nn]o\.?|number)|[Pp]atient (?:ID|[Nn]o\.?))\s*[:#]?\s*([A-Z0-9][A-Z0-9./-]*(?: (?:[A-Z](?![\p{L}\p{N}])|[A-Z0-9]*[0-9][A-Z0-9./-]*)){0,3})(?![\p{L}\p{N}])",
            Some(1),
            Some(|v, _| v.bytes().any(|c| c.is_ascii_digit()) && v.chars().count() >= 3),
        ),
        d(
            Kind::Id,
            r"(?<![\p{L}\p{N}])[A-Z][0-9]{9}(?![\p{L}\p{N}])",
            None,
            None,
        ),
        d(
            Kind::Date,
            r"(?i)(?<![\p{L}\p{N}])(?:geb\.|geboren(?: am)?|Geburtsdatum|Geb\.-?Datum|date of birth|DOB|born(?: on)?)\s*:?\s*([0-9]{1,2}\.\s?[0-9]{1,2}\.\s?(?:19|20)?[0-9]{2})",
            Some(1),
            None,
        ),
        d(
            Kind::Phone,
            r"(?<![\p{L}\p{N}_+])(?<![0-9][ .])(?:\+|00)[0-9]{1,3}[\s/-]?(?:\(0\)[\s/-]?)?[0-9]{2,5}(?:[\s/-]?[0-9]{2,8}){1,3}(?![\p{L}\p{N}])|(?<![\p{L}\p{N}_.,])(?<![0-9][ .])0[1-9][0-9]{1,4}[\s/-][0-9]{3,8}(?:[\s-][0-9]{1,5})?(?![\p{L}\p{N}])",
            None,
            Some(|v, _| v.bytes().filter(u8::is_ascii_digit).count() >= 7),
        ),
        d(
            Kind::Address,
            &format!(
                r"{B}(?:{street_words}[ -](?:{suffix})|{street_words}(?:{suffix_lower})|(?:Am|An der|Im|In der|Zum|Zur|Auf dem|Hinter der) ({WORD}))\s[0-9]{{1,4}}\s?[a-zA-Z]?{E}(?!\s?Uhr)"
            ),
            None,
            Some(|_, m| m.get(1).is_none_or(|w| !listed(NOT_A_STREET, w.as_str()))),
        ),
        d(
            Kind::Place,
            &format!(
                r"{B}(?:0[1-9]|[1-9][0-9])[0-9]{{3}}\s{name}(?:\s(?:an der|am|im)\s{name})?{E}"
            ),
            None,
            Some(|v, _| !listed(NOT_A_PLACE, v.split_whitespace().nth(1).unwrap_or_default())),
        ),
        d(
            Kind::Person,
            &format!(
                r"{B}(?:Herrn?|Frau|Hr\.|Fr\.|Dr\.|Prof\.|Mr\.?|Mrs\.?|Ms\.?)\s+(?:(?:Dr\.|Prof\.)\s+)*({name}(?:\s{name}){{0,2}}){E}"
            ),
            Some(1),
            Some(|v, _| {
                !listed(
                    NOT_A_SURNAME,
                    v.split_whitespace().next().unwrap_or_default(),
                )
            }),
        ),
        d(
            Kind::Person,
            &format!(r"{B}({name})\s({name})\s({name}){E}"),
            None,
            Some(|_, m| {
                let g = |i| m.get(i).map_or("", |x| x.as_str());
                is_first_name(g(1)) && is_first_name(g(2)) && !listed(NOT_A_SURNAME, g(3))
            }),
        ),
        d(
            Kind::Person,
            &format!(r"{B}({name})\s({name}){E}"),
            None,
            Some(|_, m| {
                let g = |i| m.get(i).map_or("", |x| x.as_str());
                is_first_name(g(1)) && !listed(NOT_A_SURNAME, g(2))
            }),
        ),
    ]
}

static DETECTORS: LazyLock<Vec<Detector>> = LazyLock::new(detectors);

/// The next char boundary after `i`.
fn next_char(text: &str, i: usize) -> usize {
    text[i..]
        .chars()
        .next()
        .map_or(text.len() + 1, |c| i + c.len_utf8())
}

/// `detect`: the personal data spans of `text`, non-overlapping, earlier
/// detectors first.
#[must_use]
pub fn detect(text: &str) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    for d in DETECTORS.iter() {
        let mut pos = 0;
        while pos <= text.len() {
            let Ok(Some(m)) = d.re.captures_from_pos(text, pos) else {
                break;
            };
            let Some(whole) = m.get(0) else { break };
            pos = if whole.end() > whole.start() {
                whole.end()
            } else {
                next_char(text, whole.start())
            };
            let value = d
                .group
                .map_or(Some(whole.as_str()), |g| m.get(g).map(|x| x.as_str()))
                .map(str::trim)
                .unwrap_or_default();
            if value.is_empty() {
                continue;
            }
            if d.accept.is_some_and(|accept| !accept(value, &m)) {
                pos = next_char(text, whole.start());
                continue;
            }
            let start = whole.start() + whole.as_str().rfind(value).unwrap_or(0);
            let end = start + value.len();
            if !spans.iter().any(|x| start < x.end && end > x.start) {
                spans.push(Span {
                    start,
                    end,
                    kind: d.kind,
                    value: value.to_owned(),
                });
            }
        }
    }
    spans.sort_by_key(|s| s.start);
    spans
}

static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[(PERSON|EMAIL|PHONE|IBAN|ADDRESS|PLACE|DATE|ID|ORG|OTHER)_([0-9]+)\]")
        .unwrap_or_else(|e| unreachable!("token pattern: {e}"))
});

/// `Pseudonyms`: one session's mapping between values and placeholders.
#[derive(Debug, Default)]
pub struct Pseudonyms {
    by_value: HashMap<String, String>,
    by_token: HashMap<String, String>,
    counts: HashMap<Kind, usize>,
    /// The texts a local model has read for values the patterns miss, by
    /// their hash.
    read: HashSet<[u8; 32]>,
}

impl Pseudonyms {
    /// Whether a local model has read `text` already ([`Self::learn`]).
    #[must_use]
    pub fn has_read(&self, text: &str) -> bool {
        self.read.contains(&text_hash(text))
    }

    /// What a local model found in `texts`: each value that stands in one of
    /// them gets a placeholder from now on. Returns how many were new.
    pub fn learn(&mut self, texts: &[String], found: &[(Kind, String)]) -> usize {
        let before = self.by_value.len();
        for (kind, value) in found {
            let value = value.trim();
            if identifies(value) && texts.iter().any(|t| t.contains(value)) {
                self.register(*kind, value);
            }
        }
        self.read.extend(texts.iter().map(|t| text_hash(t)));
        self.by_value.len() - before
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_value.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_value.is_empty()
    }

    fn register(&mut self, kind: Kind, value: &str) {
        if self.by_value.contains_key(value) {
            return;
        }
        let n = self.counts.entry(kind).or_insert(0);
        *n += 1;
        let token = format!("[{}_{n}]", kind.name());
        self.by_value.insert(value.to_owned(), token.clone());
        self.by_token.insert(token, value.to_owned());
        // The surname alone is personal data too: its own placeholder.
        if kind == Kind::Person {
            let parts: Vec<&str> = value.split_whitespace().collect();
            if let [_, .., last] = parts.as_slice()
                && last.chars().count() > 2
            {
                self.register(Kind::Person, last);
            }
        }
    }

    /// `pseudonymize`: every known and newly detected value replaced.
    pub fn pseudonymize(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        for span in detect(text) {
            self.register(span.kind, &span.value);
        }
        if self.by_value.is_empty() {
            return text.to_owned();
        }
        let mut values: Vec<&String> = self.by_value.keys().collect();
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        let alternation: Vec<String> = values
            .iter()
            .map(|v| fancy_regex::escape(v).into_owned())
            .collect();
        let Ok(matcher) = Regex::new(&format!(
            r"(?<![\p{{L}}\p{{N}}@.])(?:{})(?![\p{{L}}\p{{N}}])",
            alternation.join("|")
        )) else {
            // Never send what could not be matched: nothing leaves unreplaced
            // when the matcher fails, so the text is withheld entirely.
            return "[REDACTED]".into();
        };
        matcher
            .replace_all(text, |c: &Captures<'_, str>| {
                let v = c.get(0).map_or("", |m| m.as_str());
                self.by_value
                    .get(v)
                    .cloned()
                    .unwrap_or_else(|| v.to_owned())
            })
            .into_owned()
    }

    /// `pseudonymizeDeep`: every string in `value` pseudonymized.
    pub fn pseudonymize_deep(&mut self, value: &serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match value {
            Value::String(s) => Value::String(self.pseudonymize(s)),
            Value::Array(a) => Value::Array(a.iter().map(|v| self.pseudonymize_deep(v)).collect()),
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, v)| (k.clone(), self.pseudonymize_deep(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// `restoreDeep`: every string in `value` restored.
    #[must_use]
    pub fn restore_deep(&self, value: &serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match value {
            Value::String(s) => Value::String(self.restore(s)),
            Value::Array(a) => Value::Array(a.iter().map(|v| self.restore_deep(v)).collect()),
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, v)| (k.clone(), self.restore_deep(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// `restore`: placeholders translated back; unknown ones stay.
    #[must_use]
    pub fn restore(&self, text: &str) -> String {
        if text.is_empty() || self.by_token.is_empty() {
            return text.to_owned();
        }
        TOKEN_RE
            .replace_all(text, |c: &Captures<'_, str>| {
                let t = c.get(0).map_or("", |m| m.as_str());
                self.by_token
                    .get(t)
                    .cloned()
                    .unwrap_or_else(|| t.to_owned())
            })
            .into_owned()
    }
}

fn text_hash(text: &str) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(text.as_bytes()).into()
}

/// Whether a value a model names can stand for someone: not a placeholder,
/// and not a plain lower-case word, whose replacement everywhere would cost
/// the answer its sense.
fn identifies(value: &str) -> bool {
    value.chars().count() > 1
        && !TOKEN_RE.is_match(value).unwrap_or(true)
        && (value.contains(char::is_whitespace)
            || value
                .chars()
                .any(|c| !c.is_ascii_lowercase() && !c.is_ascii_punctuation()))
}

const MAX_SESSIONS: usize = 2_000;

type Sessions = (HashMap<String, Arc<Mutex<Pseudonyms>>>, VecDeque<String>);
static SESSIONS: LazyLock<Mutex<Sessions>> = LazyLock::new(Mutex::default);

/// `pseudonymsOf`: the session's mapping (a fresh one outside a session).
#[must_use]
pub fn pseudonyms_of(session_id: Option<&str>) -> Arc<Mutex<Pseudonyms>> {
    let Some(id) = session_id.filter(|s| !s.is_empty()) else {
        return Arc::default();
    };
    let mut guard = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
    let (map, order) = &mut *guard;
    if let Some(found) = map.get(id).cloned() {
        // ponytail: O(n) LRU touch over at most 2 000 ids.
        order.retain(|s| s != id);
        order.push_back(id.to_owned());
        return found;
    }
    let created: Arc<Mutex<Pseudonyms>> = Arc::default();
    map.insert(id.to_owned(), Arc::clone(&created));
    order.push_back(id.to_owned());
    if map.len() > MAX_SESSIONS
        && let Some(old) = order.pop_front()
    {
        map.remove(&old);
    }
    created
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(Kind, String)> {
        detect(text)
            .into_iter()
            .map(|s| (s.kind, s.value))
            .collect()
    }

    #[test]
    fn deep_round_trip() {
        let mut p = Pseudonyms::default();
        let args = serde_json::json!({"to": ["anna@example.org"], "n": 2});
        let out = p.pseudonymize_deep(&args);
        assert_eq!(out, serde_json::json!({"to": ["[EMAIL_1]"], "n": 2}));
        assert_eq!(p.restore_deep(&out), args);
    }

    #[test]
    fn detects_node_s_formats() {
        assert_eq!(
            kinds("Bitte an anna.mueller@example.de, IBAN DE89 3704 0044 0532 0130 00."),
            [
                (Kind::Email, "anna.mueller@example.de".into()),
                (Kind::Iban, "DE89 3704 0044 0532 0130 00".into())
            ]
        );
        assert_eq!(
            kinds("Herr Müller wohnt in der Musterstraße 12, 10115 Berlin, Tel. 030 1234567."),
            [
                (Kind::Person, "Müller".into()),
                (Kind::Address, "Musterstraße 12".into()),
                (Kind::Place, "10115 Berlin".into()),
                (Kind::Phone, "030 1234567".into())
            ]
        );
        assert_eq!(
            kinds("Anna Schmidt, geb. 03.04.1981, Kundennummer 4711-23 bitte"),
            [
                (Kind::Person, "Anna Schmidt".into()),
                (Kind::Date, "03.04.1981".into()),
                (Kind::Id, "4711-23".into())
            ]
        );
        // Not personal data: a sum, a date phrase, a bad IBAN, a long number.
        assert!(
            kinds("12345 Euro, Am Montag 3, DE00 0000 0000 0000 0000 00, 1 000 000 000").is_empty()
        );
    }

    /// What a local model finds is replaced like what the patterns find, and
    /// comes back; what it makes up or a plain word is not.
    #[test]
    fn values_a_model_found_are_replaced_and_restored() {
        let mut p = Pseudonyms::default();
        let text = "Oluwaseun Adeyemi of Brightwater Ltd pays the invoice.";
        assert!(!p.has_read(text));
        let found = [
            (Kind::named("person"), "Oluwaseun Adeyemi".to_owned()),
            (Kind::named("ORG"), "Brightwater Ltd".to_owned()),
            (Kind::named("PERSON"), "Nobody Here".to_owned()),
            (Kind::named("weird"), "invoice".to_owned()),
            (Kind::Id, "[ID_1]".to_owned()),
        ];
        // The full name, the surname alone and the organisation.
        assert_eq!(p.learn(&[text.to_owned()], &found), 3);
        assert!(p.has_read(text));
        let out = p.pseudonymize(text);
        assert_eq!(out, "[PERSON_1] of [ORG_1] pays the invoice.");
        assert_eq!(p.restore(&out), text);
    }

    #[test]
    fn placeholders_are_stable_and_restore() {
        let mut p = Pseudonyms::default();
        let out = p.pseudonymize("Anna Schmidt schreibt an anna@example.org.");
        assert_eq!(out, "[PERSON_1] schreibt an [EMAIL_1].");
        // The surname alone keeps its own placeholder across messages.
        assert_eq!(p.pseudonymize("Schmidt rief an."), "[PERSON_2] rief an.");
        assert_eq!(
            p.restore("[PERSON_1] und [PERSON_2], [EMAIL_1], [PERSON_9]"),
            "Anna Schmidt und Schmidt, anna@example.org, [PERSON_9]"
        );
        let a = pseudonyms_of(Some("s1"));
        a.lock().unwrap().pseudonymize("Herr Weber");
        assert_eq!(pseudonyms_of(Some("s1")).lock().unwrap().len(), 1);
        assert!(pseudonyms_of(None).lock().unwrap().is_empty());
    }
}
