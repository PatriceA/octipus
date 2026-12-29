//! What the long run saw, and what of it is wrong.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

/// What the server uses at one moment, by name.
pub type Sample = Vec<(&'static str, usize)>;

/// How much more each may be at the end than after the first third: this part
/// of it, and this number for the noise.
const MORE: f64 = 0.15;
const NOISE: &[(&str, usize)] = &[
    ("memory in MB", 40),
    ("open files", 25),
    ("threads", 10),
    ("processes", 2),
    ("connections", 5),
    ("temporary files", 10),
    ("files", 50),
];

#[derive(Default)]
struct Answers {
    count: usize,
    longest: Duration,
    /// By status, the start of one answer and how many there were.
    refused: BTreeMap<u16, (String, usize)>,
}

#[derive(Default)]
pub struct Seen {
    answers: Mutex<BTreeMap<String, Answers>>,
    wrong: Mutex<BTreeMap<String, usize>>,
}

impl Seen {
    pub fn answer(&self, what: &str, status: u16, text: &str, took: Duration) {
        // An id says nothing here.
        let what = what
            .split('/')
            .map(|part| if part.len() == 36 { "{id}" } else { part });
        let what = what.collect::<Vec<_>>().join("/");
        let mut all = self.answers.lock().unwrap();
        let answers = all.entry(what).or_default();
        answers.count += 1;
        answers.longest = answers.longest.max(took);
        if !(200..400).contains(&status) {
            let start = || (text.chars().take(200).collect(), 0);
            answers.refused.entry(status).or_insert_with(start).1 += 1;
        }
    }

    pub fn wrong(&self, what: &str) {
        let what = what.chars().take(400).collect();
        *self.wrong.lock().unwrap().entry(what).or_default() += 1;
    }

    /// Print everything, and return what is wrong.
    pub fn report(&self, samples: &[Sample], log: &str) -> Vec<String> {
        let mut wrong: Vec<String> = Vec::new();
        for (what, count) in &*self.wrong.lock().unwrap() {
            wrong.push(format!("{count} times: {what}"));
        }
        let answers = self.answers.lock().unwrap();
        let all: usize = answers.values().map(|a| a.count).sum();
        println!("{all} requests to {} addresses", answers.len());
        for (what, answers) in &*answers {
            for (status, (text, count)) in &answers.refused {
                let line = format!("{what}: {status}, {count} of {}: {text}", answers.count);
                if (400..500).contains(status) {
                    println!("{line}");
                } else {
                    wrong.push(line);
                }
            }
        }
        let mut slow: Vec<_> = answers.iter().map(|(w, a)| (a.longest, w)).collect();
        slow.sort();
        for (longest, what) in slow.iter().rev().take(10) {
            println!("up to {longest:.1?}: {what}");
        }
        for (name, noise) in NOISE {
            let line: Vec<usize> = samples
                .iter()
                .filter_map(|s| s.iter().find(|(n, _)| n == name))
                .map(|(_, value)| *value)
                .collect();
            println!("{name}: {line:?}");
            let sixth = line.len() / 6;
            let mean = |part: &[usize]| part.iter().sum::<usize>() / part.len().max(1);
            // The first third is the warm-up.
            let before = mean(&line[2 * sixth..3 * sixth]);
            let after = mean(&line[line.len() - sixth..]);
            #[allow(clippy::cast_precision_loss)]
            if after as f64 > before as f64 * (1.0 + MORE) + *noise as f64 {
                wrong.push(format!("{name} grew from {before} to {after}: {line:?}"));
            }
        }
        for (line, count) in errors(log) {
            wrong.push(format!("in the log, {count} times: {line}"));
        }
        wrong
    }
}

/// The errors and panics of the server's log, by message.
fn errors(log: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for line in log.lines() {
        let entry: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
        if entry["level"] == "ERROR" || line.contains("panicked at") {
            let fields = &entry["fields"];
            let message = fields["message"].as_str().unwrap_or(line);
            let why = fields["error"].as_str().or(fields["detail"].as_str());
            let message = format!("{message}: {}", why.unwrap_or_default());
            *found
                .entry(message.chars().take(300).collect())
                .or_default() += 1;
        }
    }
    found
}

/// The process and all it started.
pub fn of_process(id: u32) -> Sample {
    let mut all = vec![id];
    let mut at = 0;
    while let Some(id) = all.get(at) {
        let children = std::fs::read_dir(format!("/proc/{id}/task"));
        for task in children.into_iter().flatten().flatten() {
            let text = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
            all.extend(
                text.split_whitespace()
                    .filter_map(|id| id.parse::<u32>().ok()),
            );
        }
        at += 1;
    }
    let (mut memory, mut files, mut threads) = (0, 0, 0);
    for id in &all {
        let status = std::fs::read_to_string(format!("/proc/{id}/status")).unwrap_or_default();
        let number = |name: &str| {
            let line = status.lines().find_map(|l| l.strip_prefix(name));
            let value = line.and_then(|l| l.split_whitespace().next()?.parse::<usize>().ok());
            value.unwrap_or(0)
        };
        memory += number("VmRSS:");
        threads += number("Threads:");
        files += std::fs::read_dir(format!("/proc/{id}/fd")).map_or(0, Iterator::count);
    }
    vec![
        ("memory in MB", memory / 1024),
        ("open files", files),
        ("threads", threads),
        ("processes", all.len()),
    ]
}

/// How many files `dir` holds, at any depth.
pub fn files(dir: &Path) -> usize {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|e| match e.file_type() {
            Ok(kind) if kind.is_dir() => files(&e.path()),
            _ => 1,
        })
        .sum()
}
