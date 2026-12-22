//! Read-only patch preparation. Execution lives in a separate child module.
#[path = "patch_executor.rs"]
mod executor;
use super::{Runtime, hash, openat};
pub(super) use executor::complete_report;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::{CStr, CString},
    fs::{File, Metadata},
    io::Read,
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::fs::MetadataExt,
    },
};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub(crate) const FILE_BYTES: usize = 65536;
const ARG_BYTES: usize = 1024 * 1024;
const TOTAL_BYTES: usize = 256 * 1024;
const PREVIEW_CHARS: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    Json,
    Shape,
    Version,
    Limit,
    Path,
    Hash,
    Text,
    Edit,
    Conflict,
    Replay,
    ReadRequired,
    StaleState,
    UnsupportedMetadata,
    Filesystem,
    Canceled,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PatchError {
    pub reason: Reason,
    pub location: String,
    pub detail: String,
}
impl std::fmt::Display for PatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", quoted(&self.location), self.detail)
    }
}
type Result<T> = std::result::Result<T, PatchError>;
fn error(reason: Reason, location: &str, detail: impl std::fmt::Display) -> PatchError {
    PatchError {
        reason,
        location: location.into(),
        detail: crate::terminal::text(&detail.to_string()),
    }
}
fn traversal_error(path: &str, e: crate::action::PrepareError) -> PatchError {
    match e {
        crate::action::PrepareError::Refused(reason) => error(Reason::Path, path, reason),
        other => io(path, other),
    }
}
fn io(location: &str, e: impl std::fmt::Display) -> PatchError {
    error(Reason::Filesystem, location, e)
}

// Serde also accepts positional arrays for derived structs. Require a map
// without collecting it into a Value, which would hide duplicate fields.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Visitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Visitor<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }
        d.deserialize_map(Visitor(std::marker::PhantomData))
    }
}

fn object_list<'de, D, T>(d: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    let objects = Vec::<Object<T>>::deserialize(d)?;
    Ok(objects.into_iter().map(|Object(item)| item).collect())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u64,
    #[serde(deserialize_with = "object_list")]
    changes: Vec<Change>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Change {
    Add {
        path: String,
        content: String,
    },
    Update {
        path: String,
        sha256: String,
        #[serde(deserialize_with = "object_list")]
        edits: Vec<Edit>,
    },
    Delete {
        path: String,
        sha256: String,
    },
    Move {
        path: String,
        to: String,
        sha256: String,
    },
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    old_text: String,
    new_text: String,
}

impl Edit {
    fn range_in(&self, before: &str) -> std::result::Result<std::ops::Range<usize>, &'static str> {
        let start = before
            .find(&self.old_text)
            .ok_or("Anchor is absent from original bytes")?;
        // Start one character later so overlapping occurrences (aa in aaa) count.
        let next = start + before[start..].chars().next().unwrap().len_utf8();
        if before[next..].contains(&self.old_text) {
            return Err("Anchor must occur exactly once in original bytes");
        }
        Ok(start..start + self.old_text.len())
    }

    // Compare isolated effects without applying the file size limit to an
    // intermediate result. Another edit in the same update may shrink it.
    fn isolated_result(&self, before: &str) -> Option<String> {
        let range = self.range_in(before).ok()?;
        let mut after = before.to_owned();
        after.replace_range(range, &self.new_text);
        Some(after)
    }
}

// Rejected calls have no parsed Change. Only expose known operation labels.
pub(crate) fn operation_name(op: &Value) -> Option<&str> {
    op.as_str()
        .filter(|name| matches!(*name, "add" | "update" | "delete" | "move"))
}

impl Change {
    fn path(&self) -> &str {
        match self {
            Self::Add { path, .. }
            | Self::Update { path, .. }
            | Self::Delete { path, .. }
            | Self::Move { path, .. } => path,
        }
    }
    fn destination(&self) -> Option<&str> {
        match self {
            Self::Add { path, .. } => Some(path),
            Self::Move { to, .. } => Some(to),
            _ => None,
        }
    }
    fn digest(&self) -> Option<&str> {
        match self {
            Self::Add { .. } => None,
            Self::Update { sha256, .. }
            | Self::Delete { sha256, .. }
            | Self::Move { sha256, .. } => Some(sha256),
        }
    }
    fn edits(&self) -> &[Edit] {
        match self {
            Self::Update { edits, .. } => edits,
            _ => &[],
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            Self::Add { .. } => "add",
            Self::Update { .. } => "update",
            Self::Delete { .. } => "delete",
            Self::Move { .. } => "move",
        }
    }
}
/// Constructible only through the pure, bounded parser.
#[derive(Debug)]
pub(crate) struct PatchIntent {
    changes: Vec<Change>,
}
fn folded(path: &str) -> String {
    path.nfd()
        .flat_map(char::to_lowercase)
        .case_fold()
        .nfd()
        .collect()
}
pub(crate) fn source_path(args: &Value) -> Result<&str> {
    let path = args["path"]
        .as_str()
        .filter(|_| args.as_object().is_some_and(|o| o.len() == 1))
        .ok_or_else(|| error(Reason::Shape, "$", "Expected only a string path"))?;
    validate_path(path)?;
    Ok(path)
}

pub(super) fn validate_path(path: &str) -> Result<()> {
    if path.len() > 4096 || path.split('/').count() > 32 {
        return Err(error(
            Reason::Limit,
            path,
            "Path exceeds 4096 bytes or 32 components",
        ));
    }
    if path.contains('\0')
        || path
            .split('/')
            .any(|c| c.is_empty() || matches!(c, "." | "..") || c.eq_ignore_ascii_case(".git"))
    {
        return Err(error(
            Reason::Path,
            path,
            "Use nonempty relative components without . .. or .git",
        ));
    }
    Ok(())
}
fn validate_text(text: &str, location: &str) -> Result<()> {
    if text.len() > FILE_BYTES {
        return Err(error(Reason::Limit, location, "Text exceeds 64 KiB"));
    }
    if text.contains('\0') {
        return Err(error(Reason::Text, location, "NUL text is unsupported"));
    }
    Ok(())
}
impl PatchIntent {
    pub(crate) fn parse(arguments: &[u8]) -> Result<Self> {
        if arguments.len() > ARG_BYTES {
            return Err(error(Reason::Limit, "$", "Arguments exceed 1 MiB"));
        }
        std::str::from_utf8(arguments).map_err(|e| error(Reason::Text, "$", e))?;
        let Object(raw): Object<Envelope> = serde_json::from_slice(arguments).map_err(|e| {
            error(
                if e.is_data() {
                    Reason::Shape
                } else {
                    Reason::Json
                },
                "$",
                e,
            )
        })?;
        if raw.version != 2 {
            return Err(error(
                Reason::Version,
                "version",
                "Only version 2 is supported",
            ));
        }
        if raw.changes.is_empty() || raw.changes.len() > 8 {
            return Err(error(Reason::Limit, "changes", "Expected 1–8 changes"));
        }
        let mut paths = Vec::new();
        let mut total = 0;
        for (i, change) in raw.changes.iter().enumerate() {
            let location = format!("changes[{i}]");
            validate_path(change.path())?;
            paths.push(change.path());
            if let Change::Move { to, .. } = change {
                validate_path(to)?;
                paths.push(to);
            }
            if change.digest().is_some_and(|digest| {
                digest.len() != 64
                    || !digest
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            }) {
                return Err(error(
                    Reason::Hash,
                    &location,
                    "sha256 must be 64 lowercase hex characters",
                ));
            }
            if let Change::Add { content, .. } = change {
                validate_text(content, &location)?;
                total += content.len();
            }
            let edits = change.edits();
            if edits.len() > 16 || (matches!(change, Change::Update { .. }) && edits.is_empty()) {
                return Err(error(
                    Reason::Limit,
                    &location,
                    "Expected 1–16 update edits",
                ));
            }
            for (j, edit) in edits.iter().enumerate() {
                let location = format!("{location}.edits[{j}]");
                validate_text(&edit.old_text, &location)?;
                validate_text(&edit.new_text, &location)?;
                if edit.old_text.is_empty() || edit.old_text == edit.new_text {
                    return Err(error(
                        Reason::Edit,
                        &location,
                        "Edit needs a nonempty anchor and different replacement",
                    ));
                }
            }
        }
        if total > TOTAL_BYTES {
            return Err(error(
                Reason::Limit,
                "changes",
                "Total resulting content exceeds 256 KiB",
            ));
        }
        // Conservative case/canonical-equivalence policy on every volume. Actual
        // descriptor identities below additionally catch filesystem-specific aliases.
        for (i, path) in paths.iter().enumerate() {
            let a = folded(path);
            for other in &paths[..i] {
                let b = folded(other);
                if a == b || a.starts_with(&(b.clone() + "/")) || b.starts_with(&(a.clone() + "/"))
                {
                    return Err(error(
                        Reason::Conflict,
                        path,
                        format!("Path conflicts with {other:?}"),
                    ));
                }
            }
        }
        Ok(Self {
            changes: raw.changes,
        })
    }
}
fn edited(before: &str, edits: &[Edit], location: &str) -> Result<String> {
    let mut ranges = Vec::new();
    for edit in edits {
        let range = edit
            .range_in(before)
            .map_err(|detail| error(Reason::Edit, location, detail))?;
        ranges.push((range.start, range.end, edit.new_text.as_str()));
    }
    ranges.sort_by_key(|r| r.0);
    if ranges.windows(2).any(|r| r[0].1 > r[1].0) {
        return Err(error(
            Reason::Edit,
            location,
            "Original-byte edit ranges overlap",
        ));
    }
    let size = ranges.iter().fold(before.len() as i64, |n, (a, b, s)| {
        n - (b - a) as i64 + s.len() as i64
    });
    if size > FILE_BYTES as i64 {
        return Err(error(Reason::Limit, location, "Result exceeds 64 KiB"));
    }
    let mut out = String::with_capacity(size as usize);
    let mut end = 0;
    for (a, b, replacement) in ranges {
        out.push_str(&before[end..a]);
        out.push_str(replacement);
        end = b;
    }
    out.push_str(&before[end..]);
    if !edits.is_empty() && out == before {
        return Err(error(Reason::Edit, location, "Combined edits are a no-op"));
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Identity {
    device: u64,
    inode: u64,
}
impl Identity {
    fn new(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Fingerprint {
    identity: Identity,
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl Fingerprint {
    pub(super) fn new(m: &Metadata) -> Self {
        Self {
            identity: Identity::new(m),
            mode: m.mode(),
            uid: m.uid(),
            gid: m.gid(),
            links: m.nlink(),
            bytes: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }

    pub(super) fn matches_after_rename(mut self, before: &Self) -> bool {
        // The exchange itself can update inode change time.
        self.changed = before.changed;
        self == *before
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReadEvidence {
    state: Fingerprint,
    sha256: String,
    content: String,
    metadata: Option<MetadataObservation>,
}
impl ReadEvidence {
    pub(super) fn captured(&self) -> bool {
        self.metadata.is_some()
    }
    pub(super) fn new(
        parent: &File,
        name: &str,
        m: &Metadata,
        sha256: &str,
        content: &str,
    ) -> Self {
        // An internal observation needs both file identity and metadata.
        // A raced or failed descriptor capture leaves read evidence unavailable.
        let state = Fingerprint::new(m);
        let metadata = (|| {
            let file = openat(parent, name, libc::O_RDONLY | libc::O_NONBLOCK, 0).ok()?;
            if Fingerprint::new(&file.metadata().ok()?) != state {
                return None;
            }
            let observed = inspect_metadata(&file, m);
            (Fingerprint::new(&file.metadata().ok()?) == state).then_some(observed)
        })();
        Self {
            state,
            sha256: sha256.into(),
            content: content.into(),
            metadata,
        }
    }
}
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Source {
    state: Fingerprint,
    metadata: MetadataObservation,
    content: String,
    sha256: String,
}
#[derive(Debug, Serialize)]
struct Operation {
    op: String,
    path: String,
    to: Option<String>,
    before: Option<Source>,
    after: Option<String>,
    after_sha256: Option<String>,
    before_bytes: usize,
    after_bytes: usize,
    destination_absent: bool,
    mode: Option<u32>,
    edits: Vec<Edit>,
    constraints: Vec<&'static str>,
}
#[derive(Debug, Serialize)]
struct NewDirectory {
    path: String,
    first_change: usize,
    mode: u32,
}
#[derive(Debug, Serialize)]
pub(crate) struct PatchPlan {
    version: u8,
    root: Fingerprint,
    parents: BTreeMap<String, Fingerprint>,
    new_directories: Vec<NewDirectory>,
    operations: Vec<Operation>,
    total_result_bytes: usize,
    constraints: Vec<&'static str>,
}

// Task-private replay evidence. Compare edits on the same original bytes
// even after a fresh read or a change of anchor.
pub(super) struct Effect {
    path: String,
    to: Option<String>,
    before_sha256: Option<String>,
    after_sha256: Option<String>,
    update: Option<UpdateEffect>,
}

struct UpdateEffect {
    original: String,
    replacements: Vec<Replacement>,
}

// Retain only the changed span of each validated edit. Unchanged anchor
// text must not count as a repeated insertion in a later replacement.
struct Replacement {
    range: std::ops::Range<usize>,
    text: String,
}

impl Replacement {
    fn between(original: &str, mut range: std::ops::Range<usize>, mut new: &str) -> Self {
        let mut old = &original[range.clone()];
        while let Some(ch) = old.chars().next_back() {
            let Some(rest) = new.strip_suffix(ch) else {
                break;
            };
            range.end -= ch.len_utf8();
            old = &old[..old.len() - ch.len_utf8()];
            new = rest;
        }
        while let Some(ch) = old.chars().next() {
            let Some(rest) = new.strip_prefix(ch) else {
                break;
            };
            range.start += ch.len_utf8();
            old = &old[ch.len_utf8()..];
            new = rest;
        }
        // Repeated text can put shared bytes on either side of the anchor.
        // Align insertions and deletions to the left even when a diff
        // matched an earlier copy outside this range.
        let text = if old.is_empty() != new.is_empty() {
            let unit = if new.is_empty() { old } else { new };
            let shift: usize = original[..range.start]
                .chars()
                .rev()
                .zip(unit.chars().rev().cycle())
                .take_while(|(a, b)| a == b)
                .map(|(c, _)| c.len_utf8())
                .sum();
            range = range.start - shift..range.end - shift;
            if new.is_empty() {
                String::new()
            } else {
                let (head, tail) = new.split_at(new.len() - shift % new.len());
                [tail, head].concat()
            }
        } else {
            new.to_owned()
        };
        Self { range, text }
    }

    // A wider anchor can include several independent changes. Split those
    // at unchanged words and keep offsets in the original file.
    fn changes(original: &str, target: &str) -> Vec<Self> {
        if original == target {
            return vec![];
        }
        let whole = Self::between(original, 0..original.len(), target);
        if whole.range.is_empty() || whole.text.is_empty() {
            return vec![whole];
        }
        // Keep keys, list items and call names available as anchors. A
        // separate dot isolates method suffixes when the receiver and
        // arguments also change.
        fn tokens(text: &str) -> Vec<&str> {
            use similar::DiffableStr;
            text.tokenize_words()
                .into_iter()
                .flat_map(|word| word.split_inclusive([';', '=', '.', '(', '[', ']', ',']))
                .flat_map(|part| {
                    let (word, separator) =
                        part.split_at(part.trim_end_matches([',', ']', '(', '.']).len());
                    [word, separator]
                })
                .filter(|part| !part.is_empty())
                .collect()
        }
        let old = tokens(original);
        let new = tokens(target);
        // Prefer an unchanged item over repeated separators and whitespace.
        let diff = similar::TextDiff::configure()
            .algorithm(similar::Algorithm::Patience)
            .diff_slices(&old, &new);
        let mut offset = 0;
        let mut changes = Vec::new();
        for op in diff.ops() {
            let len = old[op.old_range()].iter().map(|s| s.len()).sum::<usize>();
            if op.tag() != similar::DiffTag::Equal {
                let replacement = new[op.new_range()].concat();
                changes.push(Self::between(original, offset..offset + len, &replacement));
            }
            offset += len;
        }
        changes
    }

    fn identifier_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    fn occurrences(unit: &str, text: &str) -> impl Iterator<Item = usize> {
        // An embedded edit must be a complete unit. In particular
        // "read, " is not an insertion inside the identifier "thread",
        // and "log();" is not a standalone call inside "metrics.log();".
        let identifier = Self::identifier_char;
        text.match_indices(unit)
            .filter(move |&(start, matched)| {
                !(matched.starts_with(identifier)
                    && (text[..start].ends_with(identifier)
                        || text[..start].trim_end_matches([' ', '\t']).ends_with('.'))
                    || matched.ends_with(identifier)
                        && text[start + matched.len()..].starts_with(identifier))
            })
            .map(|(start, _)| start)
    }

    // An insertion can slide right while its leading bytes match the
    // original. Moving past a matching prefix rotates it to the end.
    fn rightmost_insertion(&self, original: &str) -> usize {
        let shift: usize = original[self.range.start..]
            .chars()
            .zip(self.text.chars().cycle())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum();
        self.range.start + shift
    }

    fn insertion_at(&self, at: usize) -> Self {
        let (prefix, rest) = self
            .text
            .split_at((at - self.range.start) % self.text.len());
        Self {
            range: at..at,
            text: [rest, prefix].concat(),
        }
    }

    // A modifier such as "await " belongs to the following word.
    // A standalone line such as "setup\n" is itself a complete edit.
    fn is_modifier(&self) -> bool {
        let word = self.text.trim();
        !word.is_empty()
            && word != self.text
            && !self.text.contains(['\r', '\n'])
            && word.chars().all(Self::identifier_char)
    }

    fn insertion_count(&self, original: &str, existing: &[Self], change: &Self) -> usize {
        // Bundling another statement can change how much of the original
        // suffix was trimmed. Intersect the equivalent insertion positions
        // and prefer a boundary outside an identifier at either end.
        if change.range.is_empty() && (change.range != self.range || self.text.contains('\n')) {
            let start = self.range.start.max(change.range.start);
            let end = self
                .rightmost_insertion(original)
                .min(change.rightmost_insertion(original));
            let Some(shared) = original.get(start..end) else {
                return 0;
            };
            let at = start + shared.trim_end_matches(Self::identifier_char).len();
            return self.insertion_at(at).aligned_insertion_count(
                original,
                existing,
                &change.insertion_at(at),
            );
        }
        // Left alignment can borrow the end of the preceding name:
        // inserting "audit();\n" after "init();\n" starts at "it".
        // If a rename absorbs that position, restore the shared suffix
        // and count complete units at the equivalent right boundary.
        if change.range.start < self.range.start && change.range.end >= self.range.start {
            let shared = &original[self.range.start..self.rightmost_insertion(original)];
            let end = self.range.start + shared.trim_end_matches(Self::identifier_char).len();
            if change.range.end < end {
                let unit = self.insertion_at(end);
                let restored = [&change.text, &original[change.range.end..end]].concat();
                // A match at the start replaces the preceding name itself.
                return Self::insertion_occurrences(&unit.text, &restored)
                    .filter(|&offset| offset > 0)
                    .count();
            }
        }
        // A rename starts at the following identifier. Rotate the insertion
        // back past any suffix borrowed from the preceding statement so
        // every copy in the replacement includes the entire inserted unit.
        if !change.range.is_empty() && self.range.start < change.range.start {
            let gap = &original[self.range.start..change.range.start];
            if !self.text.starts_with(gap) {
                return 0;
            }
            return self
                .insertion_at(change.range.start)
                .aligned_insertion_count(original, existing, change);
        }
        self.aligned_insertion_count(original, existing, change)
    }

    // A call in a newly inserted block belongs to that block. Resume
    // counting at the protected scope after its closing brace. Look for
    // braces at line boundaries so e.g. print("{") does not open a block.
    fn insertion_occurrences<'a>(unit: &'a str, text: &'a str) -> impl Iterator<Item = usize> + 'a {
        let mut scanned = 0;
        let mut depth = 0;
        Self::occurrences(unit, text).filter(move |&offset| {
            for line in text[scanned..offset].lines() {
                let line = line.trim();
                depth -= i32::from(line.starts_with('}'));
                depth += i32::from(line.ends_with('{'));
            }
            scanned = offset;
            depth == 0
        })
    }

    fn aligned_insertion_count(&self, original: &str, existing: &[Self], change: &Self) -> usize {
        let at = self.range.start;
        if change.range.end < at {
            return 0;
        }
        // Only additional copies at the insertion point repeat a delimiter.
        // A later statement or line can have its own terminator.
        if !self.text.contains(char::is_alphanumeric) {
            let rest = if change.range.start == at {
                change.text.trim_start_matches(&self.text)
            } else if change.range.end == at {
                change.text.trim_end_matches(&self.text)
            } else {
                return 0;
            };
            return (change.text.len() - rest.len()) / self.text.len();
        }
        if change.range.start == at && at < original.len() && self.is_modifier() {
            // A rename folds the modifier and its anchor into one
            // replacement. Match the current anchor so a new statement
            // before it can use the same modifier independently.
            let prefix = if change.range.is_empty() {
                Some(change.text.as_str())
            } else {
                existing
                    .iter()
                    .find(|old| old.range == change.range)
                    .map(|old| old.text.trim_start_matches(&self.text))
                    .filter(|anchor| !anchor.is_empty())
                    .and_then(|anchor| change.text.strip_suffix(anchor))
                    .filter(|prefix| !prefix.ends_with(Self::identifier_char))
            };
            if let Some(prefix) = prefix {
                let start = prefix.trim_end_matches(&self.text).len();
                return Self::occurrences(&self.text, prefix)
                    .filter(|&offset| offset >= start)
                    .count();
            }
        }
        Self::insertion_occurrences(&self.text, &change.text).count()
    }

    fn replacement_count(&self, original: &str, change: &Self) -> usize {
        if change.range.start > self.range.start || change.range.end < self.range.end {
            return 0;
        }
        // Restore shared edges trimmed by between() when extra work widens
        // the range. For example, false -> true trims the final 'e' unless
        // the same edit also appends a line.
        let prefix = &original[change.range.start..self.range.start];
        let suffix = &original[self.range.end..change.range.end];
        // Formatting can widen a value change to include the assignment
        // operator. Compare the value at this key, never a later setting.
        // Restore the shared end of the line before isolating either value.
        let value = if prefix.trim() == "=" {
            change.text.trim_start().strip_prefix('=')
        } else if prefix.is_empty()
            && original[..self.range.start].trim_end().ends_with('=')
            && (change.text.contains('#') || change.text.contains("//"))
        {
            Some(change.text.as_str())
        } else {
            None
        };
        if let Some(value) = value
            && !self.text.contains('\n')
        {
            let tail = |at| original[at..].split('\n').next().unwrap();
            let expected = [&self.text, tail(self.range.end)].concat();
            let proposed = [value, tail(change.range.end)].concat();
            // A comment can share the original value's last bytes, e.g.
            // false -> true # enable. Compare after restoring those bytes.
            let line = proposed.split('\n').next().unwrap().trim();
            return usize::from(line.strip_prefix(expected.trim()).is_some_and(|rest| {
                let rest = rest.trim_start();
                rest.is_empty() || rest.starts_with(['#', ';']) || rest.starts_with("//")
            }));
        }
        if change.range == self.range {
            return Self::occurrences(&self.text, &change.text).count();
        }
        let unit = [prefix, &self.text, suffix].concat();
        // A shared boundary fixes the position. The same value in another
        // setting does not repeat this replacement.
        Self::occurrences(&unit, &change.text)
            .filter(|&start| {
                (!prefix.is_empty() || start == 0)
                    && (!suffix.is_empty() || start + unit.len() == change.text.len())
            })
            .count()
    }

    fn deletion_count(&self, original: &str, change: &Self) -> usize {
        // Removing another identical copy with a fresh anchor extends
        // the deletion relative to the original file.
        if !change.text.is_empty()
            || change.range.start > self.range.start
            || change.range.end < self.range.end
        {
            return 0;
        }
        let unit = &original[self.range.clone()];
        // Earlier, unrelated removals in the same span do not move the
        // start of the protected run of copies.
        let removed = &original[self.range.start..change.range.end];
        (removed.len() - removed.trim_start_matches(unit).len()) / unit.len()
    }

    fn repeated_in(&self, original: &str, existing: &[Self], proposed: &[Self]) -> bool {
        let count = |changes: &[Self]| {
            changes
                .iter()
                .map(|change| {
                    if self.text.is_empty() {
                        self.deletion_count(original, change)
                    } else if self.range.is_empty() {
                        self.insertion_count(original, existing, change)
                    } else {
                        self.replacement_count(original, change)
                    }
                })
                .sum::<usize>()
        };
        if count(proposed) > count(existing) {
            return true;
        }
        // The modifier count already checks the following statement. An
        // exact addition earlier in the same insertion can modify a new one.
        if self.text.is_empty() || (self.range.is_empty() && self.is_modifier()) {
            return false;
        }
        let at_location = |change: &&Self| change.range == self.range;
        let current = existing.iter().find(at_location);
        let before = current.map_or("", |old| old.text.as_str());
        // Exact additions also cover edits within an identifier (a -> ab -> abb).
        proposed
            .iter()
            .filter(at_location)
            .any(|change| Self::between(before, 0..before.len(), &change.text).text == self.text)
    }
}

impl UpdateEffect {
    fn new(original: &str, edits: &[Edit]) -> Self {
        Self {
            original: original.to_owned(),
            // Use the same boundaries as replay checks, including separate
            // insertions on either side of an unchanged anchor.
            replacements: edits
                .iter()
                .flat_map(|edit| {
                    let target = edit.isolated_result(original).expect("validated edit");
                    Replacement::changes(original, &target)
                })
                .collect(),
        }
    }

    fn includes_deletion(&self, removed: &Replacement) -> bool {
        self.replacements
            .iter()
            .any(|r| r.text.is_empty() && r.deletion_count(&self.original, removed) > 0)
    }

    // A diff against the original can fold a retry into a neighboring change
    // (e.g. adding arguments beside an inserted method suffix). Compare the
    // retry alone, tolerating whitespace changes before the protected span.
    fn repeats_on_source(&self, source: &str, after: &str) -> bool {
        let retry = Replacement::between(source, 0..source.len(), after);
        if self.matches_retry(source, &retry) {
            return true;
        }
        if !retry.text.contains(char::is_whitespace)
            || !self
                .replacements
                .iter()
                .any(|r| !r.range.is_empty() && !r.text.is_empty())
        {
            return false;
        }
        // Use the current keys as anchors when formatting has changed.
        // A following setting may share the replacement's last bytes
        // (e.g. the 'e' in false -> true). Isolate the value at the key
        // before trimming those bytes, regardless of the following value.
        Replacement::changes(source, after).iter().any(|change| {
            if change.range.is_empty() || change.text.is_empty() {
                return false;
            }
            let Some((value, _)) = change.text.split_once(char::is_whitespace) else {
                return self.matches_retry(source, change);
            };
            let start = change.range.start;
            let end = source[start..]
                .find(char::is_whitespace)
                .map_or(source.len(), |n| start + n);
            let value = Replacement::between(source, start..end, value);
            !value.range.is_empty() && self.matches_retry(source, &value)
        })
    }

    fn matches_retry(&self, source: &str, retry: &Replacement) -> bool {
        // Deletions have their own checks. For an insertion, the offset
        // alone is ambiguous, so require the previous copy at that point.
        if retry.text.is_empty()
            || (retry.range.is_empty() && !source[retry.range.start..].starts_with(&retry.text))
        {
            return false;
        }
        self.replacements.iter().any(|prior| {
            prior.text == retry.text
                && self.original[prior.range.clone()] == source[retry.range.clone()]
                && self.same_prefix(prior.range.start, source, retry.range.start)
        })
    }

    fn same_prefix(&self, at: usize, source: &str, current: usize) -> bool {
        let before = &self.original[..at];
        let now = &source[..current];
        let significant = |c: &char| !c.is_whitespace();
        if before
            .chars()
            .filter(significant)
            .eq(now.chars().filter(significant))
        {
            return true;
        }
        // A header or changed receiver can move a fresh anchor. Require a
        // unique adjacent name and the same punctuation up to the edit.
        fn context(prefix: &str) -> (&str, &str) {
            let head = prefix.trim_end_matches(|c| !Replacement::identifier_char(c));
            let name = &head[head.trim_end_matches(Replacement::identifier_char).len()..];
            (name, &prefix[head.len()..])
        }
        let (name, gap) = context(before);
        let (current_name, current_gap) = context(now);
        !name.is_empty()
            && name == current_name
            && gap
                .chars()
                .filter(significant)
                .eq(current_gap.chars().filter(significant))
            && self.original.matches(name).count() == 1
            && source.matches(name).count() == 1
    }

    // Resolve each retry on the original bytes. Among repeated lines a
    // committed deletion can leave the very same anchor available again.
    fn repeats_deletion(&self, edits: &[Edit]) -> bool {
        if !self.replacements.iter().any(|r| r.text.is_empty()) {
            return false;
        }
        edits
            .iter()
            .filter_map(|edit| edit.isolated_result(&self.original))
            .any(|after| {
                let original = self.original.as_str();
                let whole = Replacement::between(original, 0..original.len(), &after);
                if whole.text.is_empty() {
                    return self.includes_deletion(&whole);
                }
                if whole.range.is_empty() {
                    return false;
                }
                self.repeats_line_deletion(&after)
            })
    }

    // A new line can offset a deletion. Match intact lines before shared
    // punctuation makes the word diff look like renames. Exclude separators
    // so an unchanged final line can become an interior line.
    fn repeats_line_deletion(&self, after: &str) -> bool {
        let old: Vec<_> = self.original.split('\n').collect();
        let new: Vec<_> = after.split('\n').collect();
        let diff = similar::TextDiff::from_slices(&old, &new);
        let mut offset = 0;
        for op in diff.ops() {
            let mut start = offset;
            offset += old[op.old_range()]
                .iter()
                .map(|line| line.len() + 1)
                .sum::<usize>();
            if op.tag() != similar::DiffTag::Delete {
                continue;
            }
            // A deletion at EOF takes the preceding separator.
            if offset > self.original.len() {
                start = start.saturating_sub(1);
                offset = self.original.len();
            }
            let removed = Replacement::between(&self.original, start..offset, "");
            if self.includes_deletion(&removed) {
                return true;
            }
        }
        false
    }
}

impl Effect {
    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.path.as_str()).chain(self.to.as_deref())
    }

    fn replays_update(&self, edits: &[Edit], protect_edits: bool, current: Option<&str>) -> bool {
        let Some(prior) = &self.update else {
            return false;
        };
        // Resolve fresh anchors against the bytes bound to the requested
        // hash. Stale retries must still be recognized without a fresh read.
        let source = current.unwrap_or(&prior.original);
        let same_result = |after: &str| self.after_sha256.as_ref() == Some(&hash(after.as_bytes()));
        // An original anchor can still resolve after unrelated edits have
        // changed both sides of it. Check the original result as well.
        if source != prior.original
            && edited(&prior.original, edits, &self.path).is_ok_and(|after| same_result(&after))
        {
            return true;
        }
        if protect_edits && prior.repeats_deletion(edits) {
            return true;
        }
        let existing = Replacement::changes(&prior.original, source);
        let matches = |after: String| {
            if same_result(&after) {
                return true;
            }
            if !protect_edits {
                return false;
            }
            if !existing.is_empty() && prior.repeats_on_source(source, &after) {
                return true;
            }
            let proposed = Replacement::changes(&prior.original, &after);
            prior
                .replacements
                .iter()
                .any(|r| r.repeated_in(&prior.original, &existing, &proposed))
        };
        // Check edits independently, even if a sibling anchor is stale.
        if protect_edits && edits.len() > 1 {
            let mut results = edits.iter().filter_map(|edit| edit.isolated_result(source));
            if results.any(matches) {
                return true;
            }
        }
        // Also catch the same result expressed with different edit boundaries.
        edited(source, edits, &self.path).is_ok_and(matches)
    }

    pub(super) fn replayed(
        &self,
        runtime: &Runtime,
        intent: &PatchIntent,
        denied: bool,
        result: &Value,
    ) -> bool {
        if !denied && result["executed"] != true {
            return false;
        }
        let same = |a: &str, b: &str| runtime.same_project_file(a, b) == Some(true);
        let protected = |step: &str| {
            denied
                || result["committed_substeps"]
                    .as_array()
                    .is_some_and(|steps| steps.iter().any(|s| s == step))
        };
        let protects_delete = self.after_sha256.is_none()
            || (self.to.is_some()
                && (protected("source_unlinked") || protected("source_displaced")));
        let addition = |path: &str, digest: &str| {
            (self.before_sha256.is_none() || self.to.is_some())
                && self.after_sha256.as_deref() == Some(digest)
                && same(self.to.as_deref().unwrap_or(&self.path), path)
                && protected("destination_published")
        };
        let deletion = |path: &str, digest: &str| {
            protects_delete
                && self.before_sha256.as_deref() == Some(digest)
                && same(&self.path, path)
        };
        intent.changes.iter().any(|change| match change {
            Change::Add { path, content } => addition(path, &hash(content.as_bytes())),
            Change::Delete { path, sha256 } => deletion(path, sha256),
            Change::Move { path, to, sha256 } => {
                addition(to, sha256) || deletion(path, sha256)
                    // Preserve the exact retry guard even after only mkdir.
                    || (self.before_sha256.as_ref() == Some(sha256)
                        && self.to.as_ref().is_some_and(|prior| same(prior, to))
                        && same(&self.path, path))
            }
            Change::Update {
                path,
                sha256,
                edits,
            } => {
                // Outside recovery a narrower proposal after a denial can
                // still receive its own review. Committed edits always count.
                let protect_edits = !denied
                    || runtime
                        .task_history
                        .as_ref()
                        .is_some_and(|task| task.protect_denied_updates);
                (protected("replaced") || protected("exchange_requires_recovery"))
                    && (protect_edits || self.before_sha256.as_ref() == Some(sha256))
                    && same(&self.path, path)
                    && self.replays_update(
                        edits,
                        protect_edits,
                        runtime
                            .patch_reads
                            .get(path)
                            .filter(|read| read.sha256 == *sha256)
                            .map(|read| read.content.as_str()),
                    )
            }
        })
    }
}

impl PatchPlan {
    pub(super) fn effects(&self) -> Vec<Effect> {
        self.operations
            .iter()
            .map(|op| Effect {
                path: op.path.clone(),
                to: op.to.clone(),
                before_sha256: op.before.as_ref().map(|s| s.sha256.clone()),
                after_sha256: op.after_sha256.clone(),
                update: op
                    .before
                    .as_ref()
                    .filter(|_| op.op == "update")
                    .map(|s| UpdateEffect::new(&s.content, &op.edits)),
            })
            .collect()
    }

    /// Complete owned inspection value; changing it cannot change this plan.
    pub(crate) fn inspect(&self) -> Value {
        serde_json::to_value(self).expect("serializable plan")
    }
    pub(crate) fn digest(&self) -> String {
        hash(self.inspect().to_string().as_bytes())
    }
    /// All untrusted characters escaped, including bidi/format characters.
    pub(crate) fn complete_escaped(&self) -> String {
        escape(&self.inspect().to_string())
    }
    pub(crate) fn preview(&self) -> String {
        let mut out = format!("Patch plan {} (not authorization)\n", self.digest());
        for dir in &self.new_directories {
            out.push_str(&format!(
                "mkdir {} (0700 subject to umask; change {})\n",
                quoted(&dir.path),
                dir.first_change
            ));
        }
        for (i, op) in self.operations.iter().enumerate() {
            out.push_str(&format!(
                "{i}: {} {}{} ({} -> {} bytes)\n",
                op.op,
                quoted(&op.path),
                op.to
                    .as_ref()
                    .map(|p| format!(" -> {}", quoted(p)))
                    .unwrap_or_default(),
                op.before_bytes,
                op.after_bytes
            ));
            if op.op == "move" {
                out.push_str(&format!(
                    "  unchanged content: sha256 {} ({} bytes)\n",
                    op.after_sha256.as_ref().unwrap(),
                    op.after_bytes
                ));
            }
            if let Some(source) = &op.before {
                out.push_str(&format!("  metadata: {}\n", source.metadata.summary()));
            }
            for constraint in &op.constraints {
                out.push_str(&format!("  constraint: {constraint}\n"));
            }
        }
        out.push_str("Content diffs (8192 escaped-character budget):\n");
        let mut budget = PREVIEW_CHARS;
        let mut truncated = false;
        for op in &self.operations {
            if op.op == "move" {
                continue;
            }
            let before = op.before.as_ref().map(|s| s.content.as_str()).unwrap_or("");
            let after = op.after.as_deref().unwrap_or("");
            let from = if op.before.is_none() {
                "/dev/null"
            } else {
                &op.path
            };
            let to = if op.after.is_none() {
                "/dev/null"
            } else {
                op.to.as_deref().unwrap_or(&op.path)
            };
            // A newline in a path must not manufacture extra diff headers.
            let diff = crate::action::patch_diff(&escape(from), &escape(to), before, after);
            let display: String = diff
                .chars()
                .map(|c| {
                    if c == '\n' {
                        "\n".into()
                    } else {
                        c.escape_debug().to_string()
                    }
                })
                .collect();
            let count = display.chars().count();
            out.extend(display.chars().take(budget));
            truncated |= count > budget;
            budget = budget.saturating_sub(count);
        }
        if truncated {
            out.push_str(
                "\n[Content preview truncated; inspect complete_escaped() before approval]\n",
            );
        }
        out
    }
}
fn escape(text: &str) -> String {
    text.chars().flat_map(char::escape_debug).collect()
}
fn quoted(text: &str) -> String {
    format!("\"{}\"", escape(text))
}

struct Inspection<'a> {
    runtime: &'a Runtime,
    root: Fingerprint,
    parents: BTreeMap<String, Fingerprint>,
    missing: Vec<NewDirectory>,
    // Parent identity (or planned parent path), folded child -> exact spelling.
    names: BTreeMap<(String, String), String>,
    sources: HashSet<(u64, u64)>,
    targets: HashSet<(String, String)>,
}
impl<'a> Inspection<'a> {
    fn root_unchanged(&self) -> Result<()> {
        let disk = self
            .runtime
            .root
            .symlink_metadata()
            .map_err(|e| io("root", e))?;
        let fd = self.runtime.root_fd.metadata().map_err(|e| io("root", e))?;
        if !disk.is_dir()
            || Fingerprint::new(&disk) != self.root
            || Fingerprint::new(&fd) != self.root
        {
            return Err(error(
                Reason::StaleState,
                "root",
                "Anchored project root changed",
            ));
        }
        Ok(())
    }
    fn register(&mut self, parent: &str, name: &str, location: &str) -> Result<()> {
        let key = (parent.into(), folded(name));
        match self.names.insert(key, name.into()) {
            Some(previous) if previous != name => {
                return Err(error(
                    Reason::Conflict,
                    location,
                    format!("Aliased component {previous:?}"),
                ));
            }
            _ => {}
        }
        Ok(())
    }
    fn parent(&mut self, path: &str, create: bool, change: usize) -> Result<(File, bool)> {
        let components: Vec<_> = path.split('/').collect();
        let mut fd = self.runtime.root_fd.try_clone().map_err(|e| io(path, e))?;
        let mut prefix = String::new();
        let mut missing = false;
        for component in &components[..components.len() - 1] {
            let parent_key = if missing {
                format!("planned:{prefix}")
            } else {
                let m = fd.metadata().map_err(|e| io(path, e))?;
                format!("{}:{}", m.dev(), m.ino())
            };
            name_feasible(&fd, component, path)?;
            self.register(&parent_key, component, path)?;
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            if !missing {
                if entry_exists(&fd, component, path)? {
                    fd = openat(&fd, component, libc::O_RDONLY | libc::O_DIRECTORY, 0)
                        .map_err(|e| traversal_error(path, e))?;
                    let state = Fingerprint::new(&fd.metadata().map_err(|e| io(path, e))?);
                    if self
                        .parents
                        .insert(prefix.clone(), state.clone())
                        .is_some_and(|old| old != state)
                    {
                        return Err(error(
                            Reason::StaleState,
                            path,
                            "Parent changed between inspections",
                        ));
                    }
                    continue;
                }
                if !create {
                    return Err(error(Reason::Filesystem, path, "Source parent is absent"));
                }
                creation_feasible(&fd, path)?;
                missing = true;
            }
            if !self.missing.iter().any(|p| p.path == prefix) {
                if self.missing.len() == 32 {
                    return Err(error(Reason::Limit, path, "More than 32 new directories"));
                }
                self.missing.push(NewDirectory {
                    path: prefix.clone(),
                    first_change: change,
                    mode: 0o700,
                });
            }
        }
        let key = if missing {
            format!("planned:{prefix}")
        } else {
            let m = fd.metadata().map_err(|e| io(path, e))?;
            format!("{}:{}", m.dev(), m.ino())
        };
        name_feasible(&fd, components.last().unwrap(), path)?;
        self.register(&key, components.last().unwrap(), path)?;
        if !self
            .targets
            .insert((key, folded(components.last().unwrap())))
        {
            return Err(error(
                Reason::Conflict,
                path,
                "Target aliases another source or destination on this volume",
            ));
        }
        Ok((fd, missing))
    }
    fn source(&mut self, path: &str, digest: &str, change: usize) -> Result<Source> {
        let prior = self
            .runtime
            .patch_reads
            .get(path)
            .filter(|r| r.sha256 == digest)
            .ok_or_else(|| {
                error(
                    Reason::ReadRequired,
                    path,
                    "Read this source in-session at the supplied hash",
                )
            })?;
        let (parent, _) = self.parent(path, false, change)?;
        creation_feasible(&parent, path)?; // replacement/unlink needs writable searchable parent
        let name = path.rsplit('/').next().unwrap();
        if !entry_exists(&parent, name, path)? {
            return Err(error(Reason::StaleState, path, "Source disappeared"));
        }
        let file = openat(&parent, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)
            .map_err(|e| traversal_error(path, e))?;
        let m = file.metadata().map_err(|e| io(path, e))?;
        let state = Fingerprint::new(&m);
        if state != prior.state {
            return Err(error(
                Reason::StaleState,
                path,
                "Source identity or metadata changed since read",
            ));
        }
        if !m.is_file() || m.nlink() != 1 {
            return Err(error(
                Reason::UnsupportedMetadata,
                path,
                "Need regular single-link source",
            ));
        }
        let metadata = inspect_metadata(&file, &m);
        if prior.metadata.as_ref() != Some(&metadata) {
            return Err(error(
                Reason::StaleState,
                path,
                "Source metadata changed since read or read evidence unavailable",
            ));
        }
        if !self.sources.insert((m.dev(), m.ino())) {
            return Err(error(
                Reason::Conflict,
                path,
                "Source aliases another source",
            ));
        }
        let mut bytes = Vec::new();
        (&file)
            .take((FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| io(path, e))?;
        if bytes.len() > FILE_BYTES {
            return Err(error(Reason::Limit, path, "Source exceeds 64 KiB"));
        }
        if hash(&bytes) != digest
            || inspect_metadata(&file, &file.metadata().map_err(|e| io(path, e))?) != metadata
            || Fingerprint::new(&file.metadata().map_err(|e| io(path, e))?) != state
        {
            return Err(error(
                Reason::StaleState,
                path,
                "Source changed during inspection",
            ));
        }
        let content = String::from_utf8(bytes).map_err(|e| error(Reason::Text, path, e))?;
        validate_text(&content, path)?;
        Ok(Source {
            state,
            metadata,
            content,
            sha256: digest.into(),
        })
    }
    fn destination(&mut self, path: &str, change: usize) -> Result<()> {
        let (fd, missing) = self.parent(path, true, change)?;
        if !missing {
            if entry_exists(&fd, path.rsplit('/').next().unwrap(), path)? {
                return Err(error(Reason::Conflict, path, "Destination must be absent"));
            }
            creation_feasible(&fd, path)?;
        }
        Ok(())
    }
}

fn plan_operation(change: &Change, before: Option<Source>) -> Result<Operation> {
    let after = match change {
        Change::Add { content, .. } => Some(content.clone()),
        Change::Delete { .. } => None,
        Change::Move { .. } => Some(before.as_ref().unwrap().content.clone()),
        Change::Update { .. } => Some(edited(
            &before.as_ref().unwrap().content,
            change.edits(),
            change.path(),
        )?),
    };
    let after_bytes = after.as_ref().map_or(0, String::len);
    let mut constraints = vec![match change {
        Change::Add { .. } => {
            "establish destination metadata/inheritance support before writes; create 0600 subject to umask"
        }
        Change::Update { .. } => {
            "establish metadata support before writes; safely preserve source mode, flags, ACLs and xattrs or refuse execution"
        }
        Change::Delete { .. } => {
            "establish metadata support before unlink; revalidate source mode, flags, ACLs and xattrs or refuse execution"
        }
        Change::Move { .. } => {
            "establish metadata support before destination writes; safely preserve source mode, flags, ACLs and xattrs or refuse execution; revalidate before source unlink"
        }
    }];
    if before.as_ref().is_some_and(|b| b.metadata.incomplete()) {
        constraints
            .push("metadata inspection incomplete; execution blocked until safety is established");
    }
    Ok(Operation {
        constraints,
        op: change.kind().into(),
        path: change.path().into(),
        to: if let Change::Move { to, .. } = change {
            Some(to.clone())
        } else {
            None
        },
        before_bytes: before.as_ref().map_or(0, |b| b.content.len()),
        after_bytes,
        after_sha256: after.as_ref().map(|s| hash(s.as_bytes())),
        mode: if after.is_some() {
            Some(before.as_ref().map_or(0o600, |b| b.state.mode & 0o777))
        } else {
            None
        },
        destination_absent: change.destination().is_some(),
        before,
        after,
        edits: change.edits().to_vec(),
    })
}

const PLAN_CONSTRAINTS: &[&str] = &[
    "not authorization; explicit consent to exact digest required",
    "revalidate whole plan after consent and each operation before mutation",
    "recheck anchored root, parent/source identities, metadata and hashes, and every absence",
    "exclusive parent creation (0700) and destination publication; no clobber",
    "sequential commits; record plan-owned directories and each committed substep; no rollback",
    "metadata support required before any write; safely preserve source attributes or refuse execution; add mode 0600 subject to umask",
];

impl Runtime {
    /// Read-only preparation. A returned plan grants no authority.
    pub(crate) fn prepare_patch(&self, intent: &PatchIntent) -> Result<PatchPlan> {
        self.prepare_patch_checked(intent, || {})
    }
    fn prepare_patch_checked(
        &self,
        intent: &PatchIntent,
        between_inspections: impl FnOnce(),
    ) -> Result<PatchPlan> {
        let root = Fingerprint::new(&self.root_fd.metadata().map_err(|e| io("root", e))?);
        let mut inspection = Inspection {
            runtime: self,
            root,
            parents: BTreeMap::new(),
            missing: vec![],
            names: BTreeMap::new(),
            sources: HashSet::new(),
            targets: HashSet::new(),
        };
        inspection.root_unchanged()?;
        let mut operations = Vec::new();
        let mut total = 0;
        for (i, change) in intent.changes.iter().enumerate() {
            let before = change
                .digest()
                .map(|h| inspection.source(change.path(), h, i))
                .transpose()?;
            if let Some(dest) = change.destination() {
                inspection.destination(dest, i)?;
            }
            let operation = plan_operation(change, before)?;
            total += operation.after_bytes;
            if total > TOTAL_BYTES {
                return Err(error(
                    Reason::Limit,
                    "changes",
                    "Total resulting content exceeds 256 KiB",
                ));
            }
            operations.push(operation);
        }
        between_inspections();
        // Close the inspection window by independently reopening all paths. This
        // detects changes during preparation, not future races or authorization.
        inspection.root_unchanged()?;
        for (path, state) in &inspection.parents {
            let parts: Vec<_> = path.split('/').collect();
            let fd = self.directory(&parts).map_err(|e| io(path, e))?;
            if Fingerprint::new(&fd.metadata().map_err(|e| io(path, e))?) != *state {
                return Err(error(
                    Reason::StaleState,
                    path,
                    "Parent changed during planning",
                ));
            }
        }
        // Every absence is rechecked using the same no-follow traversal; none is
        // adopted when a previously missing parent appears.
        let mut recheck = Inspection {
            runtime: self,
            root: inspection.root.clone(),
            parents: BTreeMap::new(),
            missing: vec![],
            names: BTreeMap::new(),
            sources: HashSet::new(),
            targets: HashSet::new(),
        };
        for (i, change) in intent.changes.iter().enumerate() {
            if let Some(digest) = change.digest() {
                let fresh = recheck.source(change.path(), digest, i)?;
                if operations[i].before.as_ref() != Some(&fresh) {
                    return Err(error(
                        Reason::StaleState,
                        change.path(),
                        "Source changed between inspections",
                    ));
                }
            }
            if let Some(dest) = change.destination() {
                recheck.destination(dest, i)?;
            }
        }
        recheck.root_unchanged()?;
        if recheck.parents != inspection.parents {
            return Err(error(
                Reason::StaleState,
                "parents",
                "Parent changed between inspections",
            ));
        }
        if recheck.missing.iter().map(|d| &d.path).collect::<Vec<_>>()
            != inspection
                .missing
                .iter()
                .map(|d| &d.path)
                .collect::<Vec<_>>()
        {
            return Err(error(
                Reason::StaleState,
                "parents",
                "Previously absent parent appeared",
            ));
        }
        Ok(PatchPlan {
            version: 2,
            root: inspection.root,
            parents: inspection.parents,
            new_directories: inspection.missing,
            operations,
            total_result_bytes: total,
            constraints: PLAN_CONSTRAINTS.to_vec(),
        })
    }
}

// Inspect actual names as well as the no-follow type. This catches canonical/case
// aliases on the host volume, and conservatively refuses them on sensitive ones.
fn entry_exists(parent: &File, name: &str, location: &str) -> Result<bool> {
    let names = directory_names(parent, location)?;
    let component = CString::new(name).map_err(|e| io(location, e))?;
    let exists = match super::entry_mode(parent, &component) {
        Ok(libc::S_IFLNK) => {
            return Err(error(
                Reason::Path,
                location,
                "Project paths cannot follow symlinks",
            ));
        }
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(io(location, e)),
    };
    let wanted = folded(name);
    for actual in names {
        if folded(&actual) == wanted && actual != name {
            // Canonical spellings returned by HFS/APFS can differ from input.
            // Require the exact same bytes in the plan to avoid implicit aliases.
            return Err(error(
                Reason::Conflict,
                location,
                format!("Filesystem name aliases {actual:?}"),
            ));
        }
    }
    Ok(exists)
}

// Compare names for replay prevention only. Look up both names after any
// replacement, since publishing a patch changes the inode.
fn same_entry(parent: &File, a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (
        component_identity(parent, a, a),
        component_identity(parent, b, b),
    ) {
        (Ok(Some(left)), Ok(Some(right))) => left == right,
        // A denied creation has no inode. Ask the destination volume before
        // folding absent names so case-sensitive projects keep distinct paths.
        (Ok(None), Ok(None)) => same_absent_name(parent, a, b),
        _ => false,
    }
}

fn same_absent_name(_parent: &File, a: &str, b: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: parent owns a live directory descriptor.
        let sensitive = unsafe { libc::fpathconf(_parent.as_raw_fd(), libc::_PC_CASE_SENSITIVE) };
        if sensitive == 0 {
            return folded(a) == folded(b);
        }
    }
    a == b
}

// A denied creation can have missing parents. All absent components
// inherit the name comparison rules of the nearest existing directory.
pub(super) fn same_planned_path(root: &File, left: &[&str], right: &[&str]) -> Option<bool> {
    if left.len() != right.len() {
        return Some(false);
    }
    let mut parent = root.try_clone().ok()?;
    for (i, (&a, &b)) in left.iter().zip(right).enumerate() {
        if i + 1 == left.len() {
            return Some(same_entry(&parent, a, b));
        }
        if component_identity(&parent, a, a).ok()?.is_none() {
            return Some(
                left[i..]
                    .iter()
                    .zip(&right[i..])
                    .all(|(a, b)| same_absent_name(&parent, a, b)),
            );
        }
        if !same_entry(&parent, a, b) {
            return Some(false);
        }
        parent = openat(&parent, a, libc::O_RDONLY | libc::O_DIRECTORY, 0).ok()?;
    }
    None
}

fn component_identity(parent: &File, name: &str, location: &str) -> Result<Option<Identity>> {
    let c = CString::new(name).map_err(|e| io(location, e))?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid descriptor, component string and output storage; no symlink following.
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            c.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        let st = unsafe { stat.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        return Ok(Some(Identity {
            device: st.st_dev as u64,
            inode: st.st_ino,
        }));
    }
    let e = std::io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ENOENT) {
        Ok(None)
    } else {
        Err(io(location, e))
    }
}
pub(super) fn exact_directory_name(parent: &File, name: &str) -> bool {
    directory_names(parent, name).is_ok_and(|names| names.iter().any(|actual| actual == name))
}

fn directory_names(parent: &File, location: &str) -> Result<Vec<String>> {
    let fd = openat(parent, ".", libc::O_RDONLY | libc::O_DIRECTORY, 0)
        .map_err(|e| io(location, e))?
        .into_raw_fd();
    let dir = unsafe { libc::fdopendir(fd) };
    if dir.is_null() {
        unsafe {
            libc::close(fd);
        }
        return Err(io(location, std::io::Error::last_os_error()));
    }
    struct Dir(*mut libc::DIR);
    impl Drop for Dir {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let guard = Dir(dir);
    let mut names = Vec::new();
    loop {
        #[cfg(target_os = "macos")]
        unsafe {
            *libc::__error() = 0;
        }
        #[cfg(target_os = "linux")]
        unsafe {
            *libc::__errno_location() = 0;
        }
        let entry = unsafe { libc::readdir(guard.0) };
        if entry.is_null() {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(0) {
                return Err(io(location, e));
            }
            break;
        }
        let raw = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let name = raw.to_str().map_err(|_| {
            error(
                Reason::Path,
                location,
                "Cannot safely compare non-UTF8 directory entry",
            )
        })?;
        if name != "." && name != ".." {
            names.push(name.into());
        }
        // Bound untrusted directory scanning; inability to establish collision
        // absence is a refusal, never an assumed success.
        if names.len() > 10000 {
            return Err(error(
                Reason::Limit,
                location,
                "Parent listing exceeds 10000 names",
            ));
        }
    }
    Ok(names)
}
fn name_feasible(parent: &File, name: &str, location: &str) -> Result<()> {
    // Let the actual filesystem validate the component with a read-only lookup.
    // In particular, macOS NAME_MAX is not a UTF-8 byte ceiling. Both an existing
    // entry and ENOENT establish that the name passed lookup validation; all other
    // errors (including ENAMETOOLONG) fail closed. For planned parents, use the
    // nearest existing ancestor on the same volume; execution must revalidate.
    component_identity(parent, name, location).map(|_| ())
}
fn creation_feasible(parent: &File, location: &str) -> Result<()> {
    safe_directory(parent, location)?;
    let dot = c".";
    if unsafe {
        libc::faccessat(
            parent.as_raw_fd(),
            dot.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    } != 0
    {
        return Err(io(
            location,
            "Parent is not writable/searchable by this user",
        ));
    }
    let mut fs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::fstatvfs(parent.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
        return Err(io(location, std::io::Error::last_os_error()));
    }
    if unsafe { fs.assume_init() }.f_flag & libc::ST_RDONLY != 0 {
        return Err(io(location, "Read-only filesystem"));
    }
    Ok(())
}
fn safe_directory(file: &File, location: &str) -> Result<()> {
    let m = file.metadata().map_err(|e| io(location, e))?;
    if !m.is_dir() {
        return Err(io(location, "Expected directory"));
    }
    if m.mode() & 0o7000 != 0 {
        return Err(error(
            Reason::UnsupportedMetadata,
            location,
            "Special parent mode bits can change creation or unlink semantics",
        ));
    }
    // ACL inheritance and immutable flags can invalidate predicted create modes.
    safe_parent_metadata(file, location)
}
// Observations are evidence for a future executor, never a grant to mutate.
// Keep values out of previews/plans; hashes detect same-name value changes.
const METADATA_BYTES: usize = 1024 * 1024;
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
enum Observation<T> {
    Observed(T),
    Unavailable(String),
}
impl<T> Observation<T> {
    fn unavailable(message: &str) -> Self {
        Self::Unavailable(message.into())
    }
    fn failed(operation: &str) -> Self {
        Self::Unavailable(format!(
            "{operation}: errno {}",
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        ))
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct BlobState {
    bytes: usize,
    sha256: String,
}
impl BlobState {
    fn new(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.len(),
            sha256: hash(bytes),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct XattrState {
    name: Vec<u8>,
    value: BlobState,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct MetadataObservation {
    special_mode_bits: u32,
    flags: Observation<u32>,
    xattrs: Observation<Vec<XattrState>>,
    acl: Observation<BlobState>,
}
impl MetadataObservation {
    fn incomplete(&self) -> bool {
        matches!(self.flags, Observation::Unavailable(_))
            || matches!(self.xattrs, Observation::Unavailable(_))
            || matches!(self.acl, Observation::Unavailable(_))
    }
    fn summary(&self) -> String {
        let flags = match &self.flags {
            Observation::Observed(n) => format!("observed {n}"),
            Observation::Unavailable(_) => "inspection unavailable".into(),
        };
        let xattrs = match &self.xattrs {
            Observation::Observed(v) => format!("observed {}", v.len()),
            Observation::Unavailable(_) => "inspection unavailable".into(),
        };
        let acl = match &self.acl {
            Observation::Observed(v) => format!("observed {} bytes", v.bytes),
            Observation::Unavailable(_) => "inspection unavailable".into(),
        };
        format!(
            "special mode {:#o}; flags {flags}; xattrs {xattrs}; ACL {acl}",
            self.special_mode_bits
        )
    }
}
fn inspect_metadata(file: &File, m: &Metadata) -> MetadataObservation {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as _;
        MetadataObservation {
            special_mode_bits: m.mode() & 0o7000,
            flags: Observation::Observed(m.st_flags()),
            xattrs: inspect_xattrs(file.as_raw_fd()),
            acl: inspect_acl(file.as_raw_fd()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = file;
        MetadataObservation {
            special_mode_bits: m.mode() & 0o7000,
            flags: Observation::unavailable("File flags inspection unsupported on this platform"),
            xattrs: Observation::unavailable("Xattr inspection unsupported on this platform"),
            acl: Observation::unavailable("ACL inspection unsupported on this platform"),
        }
    }
}
#[cfg(target_os = "macos")]
fn inspect_xattrs(fd: std::os::fd::RawFd) -> Observation<Vec<XattrState>> {
    // Every allocation and total value read is bounded. No retries adopt raced
    // state; a failed inspection is retained as an explicit execution constraint.
    let n = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, 0) };
    if n < 0 {
        return Observation::failed("flistxattr");
    }
    if n as usize > 65536 {
        return Observation::unavailable("Xattr names exceed 64 KiB inspection bound");
    }
    let mut names = vec![0u8; n as usize];
    if unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len(), 0) } != n {
        return Observation::unavailable("Xattr listing changed or could not be inspected");
    }
    if !names.is_empty() && names.last() != Some(&0) {
        return Observation::unavailable("Malformed xattr listing");
    }
    let mut attributes = Vec::new();
    let mut total = 0;
    for name in names.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let c = CString::new(name).expect("split xattr name");
        let size = unsafe { libc::fgetxattr(fd, c.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
        if size < 0 {
            return Observation::failed("fgetxattr size");
        }
        total += size as usize;
        if total > METADATA_BYTES {
            return Observation::unavailable("Xattr values exceed 1 MiB inspection bound");
        }
        let mut value = vec![0u8; size as usize];
        if unsafe { libc::fgetxattr(fd, c.as_ptr(), value.as_mut_ptr().cast(), value.len(), 0, 0) }
            != size
        {
            return Observation::unavailable("Xattr value changed or could not be inspected");
        }
        attributes.push(XattrState {
            name: name.to_vec(),
            value: BlobState::new(&value),
        });
    }
    attributes.sort_by(|a, b| a.name.cmp(&b.name));
    Observation::Observed(attributes)
}
#[cfg(target_os = "macos")]
fn inspect_acl(fd: std::os::fd::RawFd) -> Observation<BlobState> {
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_EXTENDED_SECURITY,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // Aligned output storage: length plus attrreference(offset, length), payload.
    let mut buffer = vec![0u32; 16384];
    if unsafe {
        libc::fgetattrlist(
            fd,
            (&mut attrs as *mut libc::attrlist).cast(),
            buffer.as_mut_ptr().cast(),
            buffer.len() * 4,
            0,
        )
    } != 0
    {
        return Observation::failed("fgetattrlist ACL");
    }
    let length = buffer[0] as usize;
    let offset = 4i64 + i64::from(buffer[1] as i32);
    let bytes = buffer[2] as usize;
    if length < 12
        || length > buffer.len() * 4
        || (bytes != 0 && (offset < 12 || offset as usize + bytes > length))
    {
        return Observation::unavailable("Invalid or oversized ACL response");
    }
    let raw = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length) };
    let payload = if bytes == 0 {
        &[]
    } else {
        &raw[offset as usize..offset as usize + bytes]
    };
    Observation::Observed(BlobState::new(payload))
}
fn safe_parent_metadata(file: &File, location: &str) -> Result<()> {
    // Existing publication parents retain the conservative feasibility policy.
    // Source inspection above records observations without executor eligibility.
    let m = file.metadata().map_err(|e| io(location, e))?;
    let observed = inspect_metadata(file, &m);
    if observed.incomplete()
        || !matches!(observed.flags, Observation::Observed(0))
        || !matches!(observed.acl, Observation::Observed(ref acl) if acl.bytes == 0)
    {
        return Err(error(
            Reason::UnsupportedMetadata,
            location,
            "Parent metadata safety cannot be established",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "patch_tests.rs"]
mod tests;
