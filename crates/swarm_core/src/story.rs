//! The check of a posted review story against the changes of its task (ADR 0013).
//!
//! The checks name problems in the words the agent sees, one line each.

use std::collections::{HashMap, HashSet};

use std::path::Path;

use swarm_protocol::story::{
    CodeRef, STORY_BYTES, STORY_CODE_PATH_BYTES, STORY_CODE_REFS, STORY_FLOWS, STORY_LANES,
    STORY_PATH_BYTES, STORY_STEPS_PER_FLOW, STORY_TITLE_CHARS, Story,
};
use swarm_protocol::{
    DiffHunk, DiffLine, DiffLineKind, FileChange, FileDiff, NotInStory, STORY_BLOCK_ROWS,
    StoryBlock,
};

use crate::Error;
use crate::git::{self, BlobShape, ChangedLines, DiffBudget, DiffScope, Fingerprint, PathChange};

/// The most problems one check reports.
const PROBLEMS_LISTED: usize = 100;

/// Parses a posted story. The error is the one line the agent sees.
pub fn parse(json: &str) -> Result<Story, String> {
    if json.len() > STORY_BYTES {
        return Err(format!(
            "the story is {} KiB; the limit is {} KiB",
            json.len().div_ceil(1024),
            STORY_BYTES >> 10,
        ));
    }

    serde_json::from_str(json).map_err(|error| format!("invalid story: {error}"))
}

/// What a ref points at in its file.
#[derive(Clone, Copy)]
enum Target {
    Whole,
    Range(u32, u32),
    Line(u32),
}

/// A path of the story with the words that name where it came from.
struct Ref<'a> {
    path: &'a str,
    target: Target,
    place: String,
    /// Step code and `other` entries cover changes. Findings and tests do not.
    covers: bool,
    other: bool,
}

fn refs(story: &Story) -> Vec<Ref<'_>> {
    let mut found = Vec::new();
    let target =
        |lines: Option<[u32; 2]>| lines.map_or(Target::Whole, |[a, b]| Target::Range(a, b));

    for step in story.flows.iter().flat_map(|flow| &flow.steps) {
        for code in &step.code {
            found.push(Ref {
                path: &code.path,
                target: target(code.lines),
                place: format!("step {}", step.id),
                covers: true,
                other: false,
            });
        }
        for test in &step.tests {
            found.push(Ref {
                path: &test.path,
                target: Target::Line(test.line),
                place: format!("test \"{}\" in step {}", test.name, step.id),
                covers: false,
                other: false,
            });
        }
    }
    for finding in &story.findings {
        for code in &finding.code {
            found.push(Ref {
                path: &code.path,
                target: target(code.lines),
                place: format!("finding {}", finding.id),
                covers: false,
                other: false,
            });
        }
    }
    for other in &story.other {
        found.push(Ref {
            path: &other.path,
            target: Target::Whole,
            place: "other".to_owned(),
            covers: true,
            other: true,
        });
    }

    found
}

/// Every id that shows up again after its first use.
fn duplicates<'a>(kind: &str, ids: impl Iterator<Item = &'a str>, problems: &mut Vec<String>) {
    let mut seen = HashSet::new();

    for id in ids {
        if !seen.insert(id) {
            problems.push(format!("duplicate {kind}: {id}"));
        }
    }
}

fn path_is_bad(path: &str) -> bool {
    path.is_empty()
        || path.starts_with('/')
        || path.split('/').any(|part| part == "." || part == "..")
}

/// Every problem of the story against the changes, one line each, empty when it passes.
pub fn check(
    story: &Story,
    changes: &[ChangedLines],
    shape: &mut dyn FnMut(&str) -> Result<Option<BlobShape>, Error>,
) -> Result<Vec<String>, Error> {
    let mut problems = Vec::new();

    limits(story, &mut problems);
    ids(story, &mut problems);
    references(story, &mut problems);

    let refs = refs(story);
    let usable = paths_and_ranges(&refs, &mut problems);
    existence(&refs, &usable, changes, shape, &mut problems)?;
    coverage(&refs, &usable, changes, &mut problems);

    if problems.len() > PROBLEMS_LISTED {
        let more = problems.len() - PROBLEMS_LISTED;
        problems.truncate(PROBLEMS_LISTED);
        problems.push(format!("and {more} more"));
    }

    Ok(problems)
}

fn limits(story: &Story, problems: &mut Vec<String>) {
    if story.lanes.len() > STORY_LANES {
        problems.push(format!(
            "too many lanes: {}, the limit is {STORY_LANES}",
            story.lanes.len()
        ));
    }
    if story.flows.len() > STORY_FLOWS {
        problems.push(format!(
            "too many flows: {}, the limit is {STORY_FLOWS}",
            story.flows.len()
        ));
    }
    for flow in &story.flows {
        if flow.steps.len() > STORY_STEPS_PER_FLOW {
            problems.push(format!(
                "too many steps: {} in flow {}, the limit is {STORY_STEPS_PER_FLOW}",
                flow.steps.len(),
                flow.id
            ));
        }
    }

    title_limit(&story.title, "the story", problems);
    for step in story.flows.iter().flat_map(|flow| &flow.steps) {
        let place = format!("step {}", step.id);

        title_limit(&step.title, &place, problems);
        code_limits(&step.code, &place, problems);
    }
    for finding in &story.findings {
        let place = format!("finding {}", finding.id);

        title_limit(&finding.title, &place, problems);
        code_limits(&finding.code, &place, problems);
    }
}

fn title_limit(title: &str, place: &str, problems: &mut Vec<String>) {
    if !(1..=STORY_TITLE_CHARS).contains(&title.chars().count()) {
        problems.push(format!(
            "bad title: the title of {place} must be 1 to {STORY_TITLE_CHARS} characters"
        ));
    }
}

fn code_limits(code: &[CodeRef], place: &str, problems: &mut Vec<String>) {
    if code.len() > STORY_CODE_REFS {
        problems.push(format!(
            "too many code refs: {} in {place}, the limit is {STORY_CODE_REFS}",
            code.len()
        ));
    }

    if code.iter().any(|found| found.path.len() > STORY_PATH_BYTES) {
        problems.push(format!(
            "path too long: a path in {place} is over {STORY_PATH_BYTES} bytes"
        ));
    }

    let path_bytes: usize = code.iter().map(|found| found.path.len()).sum();
    if path_bytes > STORY_CODE_PATH_BYTES {
        problems.push(format!(
            "too long paths: the code refs of {place} have {path_bytes} path bytes, the limit is {STORY_CODE_PATH_BYTES}"
        ));
    }
}

fn ids(story: &Story, problems: &mut Vec<String>) {
    duplicates(
        "lane",
        story.lanes.iter().map(|lane| lane.id.as_str()),
        problems,
    );
    duplicates(
        "flow",
        story.flows.iter().map(|flow| flow.id.as_str()),
        problems,
    );
    duplicates(
        "step",
        story
            .flows
            .iter()
            .flat_map(|flow| &flow.steps)
            .map(|step| step.id.as_str()),
        problems,
    );
    duplicates(
        "finding",
        story.findings.iter().map(|finding| finding.id.as_str()),
        problems,
    );
}

fn references(story: &Story, problems: &mut Vec<String>) {
    let lanes: HashSet<&str> = story.lanes.iter().map(|lane| lane.id.as_str()).collect();
    let steps: HashSet<&str> = story
        .flows
        .iter()
        .flat_map(|flow| &flow.steps)
        .map(|step| step.id.as_str())
        .collect();

    for flow in &story.flows {
        if flow.steps.is_empty() {
            problems.push(format!("no steps: flow {}", flow.id));
        }
        for step in &flow.steps {
            if step.code.is_empty() {
                problems.push(format!("no code: step {}", step.id));
            }
            if !lanes.contains(step.lane.as_str()) {
                problems.push(format!("unknown lane: {} (step {})", step.lane, step.id));
            }
        }
    }
    for finding in &story.findings {
        if let Some(step) = &finding.step
            && !steps.contains(step.as_str())
        {
            problems.push(format!("unknown step: {step} (finding {})", finding.id));
        }
    }
}

/// Reports bad paths and ranges. Returns which refs have neither.
fn paths_and_ranges(refs: &[Ref<'_>], problems: &mut Vec<String>) -> Vec<bool> {
    refs.iter()
        .map(|found| {
            if path_is_bad(found.path) {
                problems.push(format!("bad path: {} ({})", found.path, found.place));

                return false;
            }
            if let Target::Range(first, last) = found.target
                && (first == 0 || first > last)
            {
                problems.push(format!(
                    "bad range: {} {first}-{last} ({})",
                    found.path, found.place
                ));

                return false;
            }

            true
        })
        .collect()
}

fn existence(
    refs: &[Ref<'_>],
    usable: &[bool],
    changes: &[ChangedLines],
    shape: &mut dyn FnMut(&str) -> Result<Option<BlobShape>, Error>,
    problems: &mut Vec<String>,
) -> Result<(), Error> {
    let by_path: HashMap<&str, &ChangedLines> = changes
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut shapes: HashMap<&str, Option<BlobShape>> = HashMap::new();

    for (found, _) in refs.iter().zip(usable).filter(|(_, usable)| **usable) {
        let path = found.path;
        let place = &found.place;
        let listed = by_path.get(path).copied();

        // Deleted files and submodules have no blob to read.
        if listed.is_some() && (found.other || matches!(found.target, Target::Whole)) {
            continue;
        }

        let known = if let Some(known) = shapes.get(path) {
            *known
        } else {
            let known = shape(path)?;
            shapes.insert(path, known);

            known
        };

        match known {
            None if listed.is_some_and(|file| file.change == FileChange::Deleted) => {
                problems.push(format!(
                    "deleted file: {path} needs a ref without lines ({place})"
                ));
            }
            None => problems.push(format!("missing file: {path} ({place})")),
            Some(known) => match found.target {
                Target::Range(_, _) if known.binary => problems.push(format!(
                    "binary file: {path} needs a ref without lines ({place})"
                )),
                Target::Range(_, last) if last > known.lines => {
                    problems.push(format!("outside the file: {path} line {last} ({place})"));
                }
                Target::Line(line) if line == 0 || line > known.lines => {
                    problems.push(format!("outside the file: {path} line {line} ({place})"));
                }
                _ => {}
            },
        }

        if found.other && listed.is_none() {
            problems.push(format!("not changed: {path} ({place})"));
        }
    }

    Ok(())
}

fn coverage(
    refs: &[Ref<'_>],
    usable: &[bool],
    changes: &[ChangedLines],
    problems: &mut Vec<String>,
) {
    let mut covers = Covers::default();

    for (found, _) in refs
        .iter()
        .zip(usable)
        .filter(|(found, usable)| **usable && found.covers)
    {
        match found.target {
            Target::Whole => covers.add_whole(found.path),
            Target::Range(first, last) => covers.add_range(found.path, first, last),
            Target::Line(_) => {}
        }
    }

    for left in covers.uncovered(changes) {
        let path = &left.path;

        problems.push(match left.part {
            Part::Whole => format!("uncovered: {path} (whole file)"),
            Part::Added(first, last) if first == last => format!("uncovered: {path} {first}"),
            Part::Added(first, last) => format!("uncovered: {path} {first}-{last}"),
            Part::Deletion(line) => format!("uncovered: {path} deletion at line {line}"),
        });
    }
}

/// What covers changes: whole files and line ranges of the new side, by path.
#[derive(Default)]
pub struct Covers {
    whole: HashSet<String>,
    ranges: HashMap<String, Vec<(u32, u32)>>,
}

/// Changes that nothing covers, in one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uncovered {
    pub path: String,
    pub part: Part,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// A file that only a ref without lines can cover.
    Whole,
    /// Added lines, inclusive.
    Added(u32, u32),
    /// The line that stands for a run of deleted lines.
    Deletion(u32),
}

impl Covers {
    pub fn add_whole(&mut self, path: &str) {
        self.whole.insert(path.to_owned());
    }

    pub fn add_range(&mut self, path: &str, first: u32, last: u32) {
        self.ranges
            .entry(path.to_owned())
            .or_default()
            .push((first, last));
    }

    /// The changes that no cover holds, per file in the order of `changes`.
    pub fn uncovered(&mut self, changes: &[ChangedLines]) -> Vec<Uncovered> {
        for covers in self.ranges.values_mut() {
            covers.sort_unstable();
        }

        let mut left = Vec::new();
        for file in changes {
            if self.whole.contains(&file.path) {
                continue;
            }

            let uncovered = |part| Uncovered {
                path: file.path.clone(),
                part,
            };
            if file.whole_only {
                left.push(uncovered(Part::Whole));

                continue;
            }

            let covers = self.ranges.get(&file.path).map_or(&[][..], Vec::as_slice);

            let mut runs: Vec<(u32, u32)> = Vec::new();
            for range in &file.added {
                for (first, last) in uncovered_parts(*range, covers) {
                    match runs.last_mut() {
                        Some(run) if first <= run.1.saturating_add(1) => run.1 = run.1.max(last),
                        _ => runs.push((first, last)),
                    }
                }
            }
            left.extend(
                runs.into_iter()
                    .map(|(first, last)| uncovered(Part::Added(first, last))),
            );

            left.extend(
                file.deletions
                    .iter()
                    .filter(|line| {
                        !covers
                            .iter()
                            .any(|(first, last)| (first..=last).contains(line))
                    })
                    .map(|line| uncovered(Part::Deletion(*line))),
            );
        }

        left
    }
}

/// The uncovered changes as the files of "not in story". A whole file has no lines.
pub fn not_in_story(uncovered: Vec<Uncovered>) -> Vec<NotInStory> {
    let mut files: Vec<NotInStory> = Vec::new();

    for left in uncovered {
        let lines = match left.part {
            Part::Whole => None,
            Part::Added(first, last) => Some((first, last)),
            Part::Deletion(line) => Some((line, line)),
        };

        match files.last_mut() {
            Some(file) if file.path == left.path => file.lines.extend(lines),
            _ => files.push(NotInStory {
                path: left.path,
                lines: lines.into_iter().collect(),
            }),
        }
    }

    for file in &mut files {
        file.lines.sort_unstable();
    }

    files
}

/// The parts of `range` that no cover holds. `covers` is sorted by start.
fn uncovered_parts((first, last): (u32, u32), covers: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut parts = Vec::new();
    let mut next = first;

    for &(from, to) in covers {
        if to < next {
            continue;
        }
        if from > last {
            break;
        }
        if from > next {
            parts.push((next, from - 1));
        }
        if to >= last {
            return parts;
        }
        next = to + 1;
    }
    parts.push((next, last));

    parts
}

/// A path of a story as the task changed it, and its lines at the story's commit.
pub struct StoryFile {
    diff: Option<FileDiff>,
    lines: Option<Vec<String>>,
}

impl StoryFile {
    /// Reads the diff of `path` from `base` to `commit`, and its lines at `commit`.
    pub fn read(worktree: &Path, base: &str, commit: &str, path: &str) -> Result<Self, Error> {
        let path = Path::new(path);
        let diff = git::worktree_file(
            worktree,
            base,
            commit,
            DiffScope::Committed,
            path,
            &mut DiffBudget::unlimited(),
        )?
        .map(|file| file.diff);
        let lines = git::blob_lines(worktree, commit, path)?;

        Ok(Self { diff, lines })
    }

    /// The number of lines at the commit. `None` for a missing, binary or huge file.
    pub fn line_count(&self) -> Option<u32> {
        self.lines
            .as_ref()
            .map(|lines| u32::try_from(lines.len()).unwrap_or(u32::MAX))
    }
}

/// Where a code ref of a story is at a newer commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapped {
    /// The lines at the newer commit; as near as they can be when `stale`.
    pub lines: Option<[u32; 2]>,
    /// A line of the ref changed, or its file was deleted.
    pub stale: bool,
}

/// Maps the code refs of a story from the commit it was posted at to a newer commit.
pub struct Mapper<'a> {
    worktree: &'a Path,
    old: &'a str,
    new: &'a str,
    changes: Option<HashMap<String, PathChange>>,
}

impl<'a> Mapper<'a> {
    pub fn new(worktree: &'a Path, old: &'a str, new: &'a str) -> Self {
        Self {
            worktree,
            old,
            new,
            changes: None,
        }
    }

    /// Maps one ref. `new_length` is the length of its file at the newer commit. Reads
    /// the changes of all paths from git once.
    pub fn map(
        &mut self,
        path: &str,
        lines: Option<[u32; 2]>,
        new_length: Option<u32>,
    ) -> Result<Mapped, Error> {
        if self.old == self.new {
            return Ok(Mapped {
                lines,
                stale: false,
            });
        }

        let changes = match &mut self.changes {
            Some(changes) => changes,
            none => none.insert(git::path_changes(self.worktree, self.old, self.new)?),
        };
        let unchanged = PathChange::default();
        let change = changes.get(path).unwrap_or(&unchanged);

        Ok(map_lines(lines, change, new_length))
    }
}

fn map_lines(lines: Option<[u32; 2]>, change: &PathChange, new_length: Option<u32>) -> Mapped {
    let Some([first, last]) = lines else {
        return Mapped {
            lines,
            stale: change.differs || change.deleted,
        };
    };
    if change.deleted {
        return Mapped { lines, stale: true };
    }

    let mut stale = false;
    let (mut start_shift, mut end_shift) = (0_i64, 0_i64);
    let (mut start_at, mut end_at) = (None, None);

    for hunk in &change.hunks {
        let delta = i64::from(hunk.new_lines) - i64::from(hunk.old_lines);

        if hunk.old_lines > 0 {
            let old_last = hunk.old_start + hunk.old_lines - 1;

            stale |= hunk.old_start <= last && old_last >= first;
            if hunk.new_lines == 0 {
                // A deletion has the anchor that coverage gives it: the line after it,
                // or the last line at the end of the file.
                stale |= hunk.old_start + hunk.old_lines == first;
                stale |= hunk.old_start == last + 1 && new_length == Some(hunk.new_start);
            }

            if hunk.old_start <= first && first <= old_last {
                start_at = Some(if hunk.new_lines > 0 {
                    hunk.new_start
                } else {
                    hunk.new_start + 1
                });
            } else if old_last < first {
                start_shift += delta;
            }
            if hunk.old_start <= last && last <= old_last {
                end_at = Some(if hunk.new_lines > 0 {
                    hunk.new_start + hunk.new_lines - 1
                } else {
                    hunk.new_start
                });
            } else if old_last < last {
                end_shift += delta;
            }
        } else {
            // An insertion after line `old_start`.
            stale |= hunk.old_start >= first && hunk.old_start < last;
            if hunk.old_start < first {
                start_shift += delta;
            }
            if hunk.old_start < last {
                end_shift += delta;
            }
        }
    }

    let top = new_length.unwrap_or(u32::MAX).max(1);
    let clamped = |line: i64| u32::try_from(line.max(1)).map_or(top, |line| line.min(top));
    let start = clamped(start_at.map_or(i64::from(first) + start_shift, i64::from));
    let end = clamped(end_at.map_or(i64::from(last) + end_shift, i64::from)).max(start);

    Mapped {
        lines: Some([start, end]),
        stale,
    }
}

/// One row of the full diff of a file, with its line number on each side. A row without a
/// line on a side holds the number the next line of that side gets.
struct Row {
    kind: DiffLineKind,
    text: String,
    old: u32,
    new: u32,
}

enum Slot {
    Row(Row),
    /// Unchanged lines left out, so the rows around it do not touch.
    Skipped,
}

/// Builds the block of a code ref and writes what it shows into `digest`. Returns the
/// block and whether it holds a change.
pub fn story_block(
    path: &str,
    lines: Option<[u32; 2]>,
    file: &StoryFile,
    digest: &mut Fingerprint,
) -> (StoryBlock, bool) {
    let mut hunks = match lines {
        Some([first, last]) => range_hunk(file, first, last).into_iter().collect(),
        None => whole_hunks(file),
    };

    let binary = file.diff.as_ref().is_some_and(|diff| diff.binary);
    let mode_change = file.diff.as_ref().and_then(|diff| diff.mode_change);
    let change = file.diff.as_ref().map(|diff| diff.change);

    digest.write_text(path.as_bytes());
    match lines {
        Some(_) => digest.write_u64(1),
        None => digest.write_u64(0),
    }
    for line in hunks.iter().flat_map(|hunk| &hunk.lines) {
        digest.write(&[kind_byte(line.kind)]);
        digest.write_text(line.text.as_bytes());
    }
    digest.write(&[u8::from(binary)]);
    if hunks.is_empty()
        && (binary || mode_change.is_some() || lines.is_none())
        && let Some(diff) = &file.diff
    {
        digest.write_u64(diff.digest);
    }
    match mode_change {
        Some((old, new)) => {
            digest.write_u64(1);
            digest.write_u64(u64::from(old));
            digest.write_u64(u64::from(new));
        }
        None => digest.write_u64(0),
    }

    let changed = binary
        || mode_change.is_some()
        || change == Some(FileChange::Deleted)
        || hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .any(|line| matches!(line.kind, DiffLineKind::Added | DiffLineKind::Deleted));

    let truncated = cut_rows(&mut hunks, STORY_BLOCK_ROWS);

    let block = StoryBlock {
        path: path.to_owned(),
        lines: lines.map(|[first, last]| (first, last)),
        change,
        binary,
        mode_change,
        hunks,
        truncated,
    };

    (block, changed)
}

fn kind_byte(kind: DiffLineKind) -> u8 {
    match kind {
        DiffLineKind::Context => 0,
        DiffLineKind::Added => 1,
        DiffLineKind::Deleted => 2,
        DiffLineKind::NoNewline => 3,
    }
}

/// The diff hunks of the file; for a file that did not change, one hunk of its lines.
fn whole_hunks(file: &StoryFile) -> Vec<DiffHunk> {
    if let Some(diff) = &file.diff {
        return diff.hunks.clone();
    }

    let Some(lines) = file.lines.as_ref().filter(|lines| !lines.is_empty()) else {
        return Vec::new();
    };
    let count = u32::try_from(lines.len()).unwrap_or(u32::MAX);

    vec![DiffHunk {
        old_start: 1,
        old_lines: count,
        new_start: 1,
        new_lines: count,
        section: String::new(),
        lines: lines
            .iter()
            .map(|text| DiffLine {
                kind: DiffLineKind::Context,
                text: text.clone(),
            })
            .collect(),
    }]
}

/// Keeps the first `limit` rows of the hunks and fixes their counts. True when it cut.
fn cut_rows(hunks: &mut Vec<DiffHunk>, limit: usize) -> bool {
    let mut left = limit;

    for (index, hunk) in hunks.iter_mut().enumerate() {
        if hunk.lines.len() <= left {
            left -= hunk.lines.len();
            continue;
        }

        hunk.lines.truncate(left);
        (hunk.old_lines, hunk.new_lines) = counts(&hunk.lines);
        hunks.truncate(index + 1);

        return true;
    }

    false
}

fn counts(lines: &[DiffLine]) -> (u32, u32) {
    let count = |kinds: [DiffLineKind; 2]| {
        let found = lines
            .iter()
            .filter(|line| kinds.contains(&line.kind))
            .count();

        u32::try_from(found).unwrap_or(u32::MAX)
    };

    (
        count([DiffLineKind::Context, DiffLineKind::Deleted]),
        count([DiffLineKind::Context, DiffLineKind::Added]),
    )
}

/// The first line a side of a hunk covers; git names the line before when it covers none.
fn first_line(start: u32, count: u32) -> u32 {
    if count == 0 { start + 1 } else { start }
}

/// The rows of lines `first..=last` of the new file as one hunk, with the deleted rows
/// that sit directly before them, and the ones after the end of the file when `last` is
/// its last line. `None` when no row is left.
fn range_hunk(file: &StoryFile, first: u32, last: u32) -> Option<DiffHunk> {
    let hunks = file.diff.as_ref().map_or(&[][..], |diff| &diff.hunks[..]);
    let lines = file.lines.as_deref();
    let file_length = lines.map_or(0, |lines| u32::try_from(lines.len()).unwrap_or(u32::MAX));

    let slots = slots_around(hunks, lines, (first, last));
    let rows = kept_rows(slots, (first, last), file_length);
    let (old_start, new_start) = rows.first().map(|row| (row.old, row.new))?;

    let lines: Vec<DiffLine> = rows
        .into_iter()
        .map(|row| DiffLine {
            kind: row.kind,
            text: row.text,
        })
        .collect();
    let (old_lines, new_lines) = counts(&lines);

    Some(DiffHunk {
        old_start,
        old_lines,
        new_start,
        new_lines,
        section: String::new(),
        lines,
    })
}

/// Every row of the hunks, and the unchanged lines between them that are in the range.
fn slots_around(hunks: &[DiffHunk], lines: Option<&[String]>, range: (u32, u32)) -> Vec<Slot> {
    let mut slots = Vec::new();
    let mut next_new = 1_u32;
    let mut delta = 0_i64;

    for hunk in hunks {
        let mut old = first_line(hunk.old_start, hunk.old_lines);
        let mut new = first_line(hunk.new_start, hunk.new_lines);

        push_gap(&mut slots, lines, (next_new, new), delta, range);

        for line in &hunk.lines {
            slots.push(Slot::Row(Row {
                kind: line.kind,
                text: line.text.clone(),
                old,
                new,
            }));

            match line.kind {
                DiffLineKind::Context => {
                    old += 1;
                    new += 1;
                }
                DiffLineKind::Added => new += 1,
                DiffLineKind::Deleted => old += 1,
                DiffLineKind::NoNewline => {}
            }
        }

        next_new = new;
        delta = i64::from(old) - i64::from(new);
    }

    let end = lines.map_or(next_new, |lines| {
        u32::try_from(lines.len())
            .unwrap_or(u32::MAX)
            .saturating_add(1)
    });
    push_gap(&mut slots, lines, (next_new, end), delta, range);

    slots
}

/// Adds the unchanged lines `from..to` of the new file that are in the range.
fn push_gap(
    slots: &mut Vec<Slot>,
    lines: Option<&[String]>,
    (from, to): (u32, u32),
    delta: i64,
    (first, last): (u32, u32),
) {
    let low = from.max(first);
    let high = to.min(last.saturating_add(1));

    if from >= to {
        return;
    }
    if low >= high {
        slots.push(Slot::Skipped);
        return;
    }
    if from < low {
        slots.push(Slot::Skipped);
    }

    for new in low..high {
        let Some(text) = lines.and_then(|lines| lines.get(new as usize - 1)) else {
            break;
        };

        slots.push(Slot::Row(Row {
            kind: DiffLineKind::Context,
            text: text.clone(),
            old: u32::try_from(i64::from(new) + delta).unwrap_or(0),
            new,
        }));
    }

    if high < to {
        slots.push(Slot::Skipped);
    }
}

/// The rows that belong to the range.
fn kept_rows(slots: Vec<Slot>, (first, last): (u32, u32), file_length: u32) -> Vec<Row> {
    let mut keep = vec![false; slots.len()];
    // Whether the next row with a new line is kept; deleted rows follow its fate.
    let mut next_kept = file_length > 0 && last >= file_length;

    for (index, slot) in slots.iter().enumerate().rev() {
        let Slot::Row(row) = slot else {
            next_kept = false;
            continue;
        };

        match row.kind {
            DiffLineKind::Deleted => keep[index] = next_kept,
            DiffLineKind::Context | DiffLineKind::Added => {
                keep[index] = (first..=last).contains(&row.new);
                next_kept = keep[index];
            }
            DiffLineKind::NoNewline => {}
        }
    }

    let mut kept = Vec::new();
    let mut previous_kept = false;
    for (slot, keep) in slots.into_iter().zip(keep) {
        let Slot::Row(row) = slot else {
            previous_kept = false;
            continue;
        };

        // A no-newline marker belongs to the row before it.
        previous_kept = if row.kind == DiffLineKind::NoNewline {
            previous_kept
        } else {
            keep
        };
        if previous_kept {
            kept.push(row);
        }
    }

    kept
}

#[cfg(test)]
mod tests {
    use swarm_protocol::story::{CodeRef, Finding, Flow, Lane, OtherChange, Step, TestRef};

    use super::*;

    fn whole(path: &str) -> CodeRef {
        CodeRef {
            path: path.to_owned(),
            lines: None,
        }
    }

    fn lines(path: &str, first: u32, last: u32) -> CodeRef {
        CodeRef {
            path: path.to_owned(),
            lines: Some([first, last]),
        }
    }

    fn step(id: &str, code: Vec<CodeRef>) -> Step {
        Step {
            id: id.to_owned(),
            title: id.to_owned(),
            lane: "app".to_owned(),
            depth: 0,
            symbols: Vec::new(),
            what: "what".to_owned(),
            code,
            tests: Vec::new(),
        }
    }

    fn flow(id: &str, steps: Vec<Step>) -> Flow {
        Flow {
            id: id.to_owned(),
            title: id.to_owned(),
            summary: "summary".to_owned(),
            steps,
        }
    }

    fn story(flows: Vec<Flow>) -> Story {
        Story {
            title: "title".to_owned(),
            overview: "overview".to_owned(),
            lanes: vec![Lane {
                id: "app".to_owned(),
                label: "App".to_owned(),
            }],
            flows,
            other: Vec::new(),
            findings: Vec::new(),
        }
    }

    fn one_step(code: Vec<CodeRef>) -> Story {
        story(vec![flow("flow", vec![step("keep", code)])])
    }

    fn changed(path: &str, added: &[(u32, u32)], deletions: &[u32]) -> ChangedLines {
        ChangedLines {
            path: path.to_owned(),
            change: FileChange::Modified,
            whole_only: false,
            added: added.to_vec(),
            deletions: deletions.to_vec(),
        }
    }

    fn whole_only(path: &str, change: FileChange) -> ChangedLines {
        ChangedLines {
            path: path.to_owned(),
            change,
            whole_only: true,
            added: Vec::new(),
            deletions: Vec::new(),
        }
    }

    /// Every path has 100 text lines, except those named here.
    fn problems_of(story: &Story, changes: &[ChangedLines]) -> Vec<String> {
        problems_with(story, changes, |path| match path {
            "missing.rs" => None,
            "image.png" => Some(BlobShape {
                lines: 1,
                binary: true,
            }),
            _ => Some(BlobShape {
                lines: 100,
                binary: false,
            }),
        })
    }

    fn problems_with(
        story: &Story,
        changes: &[ChangedLines],
        known: impl Fn(&str) -> Option<BlobShape>,
    ) -> Vec<String> {
        check(story, changes, &mut |path| Ok(known(path))).expect("check")
    }

    #[test]
    fn a_story_that_covers_every_change_passes() {
        let story = one_step(vec![lines("a.rs", 10, 20)]);
        let changes = [changed("a.rs", &[(10, 12), (15, 20)], &[13])];

        assert_eq!(problems_of(&story, &changes), Vec::<String>::new());
    }

    #[test]
    fn a_story_over_the_size_limit_is_refused_with_its_size() {
        let json = " ".repeat(STORY_BYTES + 1);

        assert_eq!(
            parse(&json),
            Err("the story is 1025 KiB; the limit is 1024 KiB".to_owned())
        );
    }

    #[test]
    fn a_story_that_is_not_json_is_refused_in_one_line() {
        let error = parse("{").expect_err("refused");

        assert!(error.starts_with("invalid story: "), "{error}");
        assert!(!error.contains('\n'));
    }

    /// A story whose step and finding sit at every limit of a title and of code refs.
    fn at_the_limits() -> Story {
        let path = "a".repeat(STORY_CODE_PATH_BYTES / STORY_CODE_REFS);
        let code: Vec<CodeRef> = (0..STORY_CODE_REFS).map(|_| whole(&path)).collect();
        let title = "x".repeat(STORY_TITLE_CHARS);

        let mut step = step("keep", code.clone());
        step.title.clone_from(&title);
        let mut story = story(vec![flow("flow", vec![step])]);
        story.title.clone_from(&title);
        story.findings.push(Finding {
            id: "f".to_owned(),
            title,
            body: "body".to_owned(),
            step: None,
            code,
        });

        story
    }

    fn limit_problems(story: &Story) -> Vec<String> {
        let mut problems = Vec::new();
        limits(story, &mut problems);

        problems
    }

    #[test]
    fn a_story_at_every_title_and_code_ref_limit_has_no_limit_problem() {
        assert_eq!(limit_problems(&at_the_limits()), Vec::<String>::new());
    }

    #[test]
    fn a_step_comment_on_a_story_at_the_limits_is_accepted() {
        let story = at_the_limits();
        let step = &story.flows[0].steps[0];
        let anchor = swarm_protocol::StepAnchor {
            step: Some(step.id.clone()),
            title: step.title.clone(),
            code: step.code.clone(),
            finding: None,
        };

        assert!(crate::comments::check_step(&anchor, Some(&story)).is_ok());
    }

    #[test]
    fn titles_over_the_limit_or_empty_are_refused() {
        let mut story = at_the_limits();
        story.title = String::new();
        story.flows[0].steps[0].title.push('x');
        story.findings[0].title = "é".repeat(STORY_TITLE_CHARS + 1);

        assert_eq!(
            limit_problems(&story),
            [
                "bad title: the title of the story must be 1 to 200 characters",
                "bad title: the title of step keep must be 1 to 200 characters",
                "bad title: the title of finding f must be 1 to 200 characters",
            ]
        );
    }

    #[test]
    fn too_many_code_refs_are_refused_on_steps_and_findings() {
        let mut story = at_the_limits();
        story.flows[0].steps[0].code.push(whole("b"));
        story.findings[0].code.push(whole("b"));

        let problems = limit_problems(&story);

        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("too many code refs: 51 in step keep")),
            "{problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("too many code refs: 51 in finding f")),
            "{problems:?}"
        );
    }

    #[test]
    fn code_refs_with_too_long_paths_are_refused() {
        let mut story = at_the_limits();
        story.flows[0].steps[0].code[0]
            .path
            .push_str(&"a".repeat(50));
        story.findings[0].code = vec![whole(&"a".repeat(STORY_PATH_BYTES + 1))];

        let problems = limit_problems(&story);

        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("too long paths: the code refs of step keep")),
            "{problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("path too long: a path in finding f")),
            "{problems:?}"
        );
    }

    #[test]
    fn too_many_lanes_flows_and_steps_are_refused() {
        let mut story = story(
            (0..31)
                .map(|index| flow(&format!("f{index}"), Vec::new()))
                .collect(),
        );
        story.lanes = (0..9)
            .map(|index| Lane {
                id: format!("l{index}"),
                label: "Lane".to_owned(),
            })
            .collect();
        story.flows[0].steps = (0..51)
            .map(|index| step(&format!("s{index}"), vec![whole("a.rs")]))
            .collect();

        let problems = problems_of(&story, &[]);

        assert_eq!(problems[0], "too many lanes: 9, the limit is 8");
        assert_eq!(problems[1], "too many flows: 31, the limit is 30");
        assert_eq!(
            problems[2],
            "too many steps: 51 in flow f0, the limit is 50"
        );
    }

    #[test]
    fn repeated_ids_are_refused_and_step_ids_are_unique_across_flows() {
        let mut story = story(vec![
            flow("flow", vec![step("keep", vec![whole("a.rs")])]),
            flow("flow", vec![step("keep", vec![whole("a.rs")])]),
        ]);
        story.lanes.push(story.lanes[0].clone());
        story.findings = vec![
            Finding {
                id: "bug".to_owned(),
                title: "Bug".to_owned(),
                body: "Body".to_owned(),
                step: None,
                code: Vec::new(),
            };
            2
        ];

        let problems = problems_of(&story, &[]);

        assert_eq!(
            problems,
            [
                "duplicate lane: app",
                "duplicate flow: flow",
                "duplicate step: keep",
                "duplicate finding: bug"
            ]
        );
    }

    #[test]
    fn a_flow_without_steps_and_a_step_without_code_are_refused() {
        let story = story(vec![
            flow("empty", Vec::new()),
            flow("full", vec![step("bare", Vec::new())]),
        ]);

        assert_eq!(
            problems_of(&story, &[]),
            ["no steps: flow empty", "no code: step bare"]
        );
    }

    #[test]
    fn an_unknown_lane_and_an_unknown_step_are_named() {
        let mut story = one_step(vec![whole("a.rs")]);
        story.flows[0].steps[0].lane = "deamon".to_owned();
        story.findings = vec![Finding {
            id: "bug".to_owned(),
            title: "Bug".to_owned(),
            body: "Body".to_owned(),
            step: Some("nope".to_owned()),
            code: Vec::new(),
        }];

        assert_eq!(
            problems_of(&story, &[]),
            [
                "unknown lane: deamon (step keep)",
                "unknown step: nope (finding bug)"
            ]
        );
    }

    #[test]
    fn bad_paths_are_refused_everywhere_a_path_shows_up() {
        let mut story = one_step(vec![whole(""), whole("/etc/passwd")]);
        story.flows[0].steps[0].code.push(whole("a/../b"));
        story.flows[0].steps[0].code.push(whole("./a"));
        story.flows[0].steps[0].tests = vec![TestRef {
            name: "works".to_owned(),
            path: "..".to_owned(),
            line: 1,
        }];
        story.other = vec![OtherChange {
            path: "/x".to_owned(),
            reason: "why".to_owned(),
        }];

        assert_eq!(
            problems_of(&story, &[]),
            [
                "bad path:  (step keep)",
                "bad path: /etc/passwd (step keep)",
                "bad path: a/../b (step keep)",
                "bad path: ./a (step keep)",
                "bad path: .. (test \"works\" in step keep)",
                "bad path: /x (other)",
            ]
        );
    }

    #[test]
    fn a_range_that_starts_at_zero_or_runs_backwards_is_refused() {
        let mut story = one_step(vec![lines("a.rs", 0, 5), lines("a.rs", 9, 3)]);
        story.findings = vec![Finding {
            id: "bug".to_owned(),
            title: "Bug".to_owned(),
            body: "Body".to_owned(),
            step: None,
            code: vec![lines("a.rs", 4, 2)],
        }];

        assert_eq!(
            problems_of(&story, &[]),
            [
                "bad range: a.rs 0-5 (step keep)",
                "bad range: a.rs 9-3 (step keep)",
                "bad range: a.rs 4-2 (finding bug)",
            ]
        );
    }

    #[test]
    fn a_missing_file_is_refused_unless_a_whole_ref_names_a_deleted_file() {
        let story = story(vec![flow(
            "flow",
            vec![
                step("gone", vec![whole("missing.rs")]),
                step("ranged", vec![lines("missing.rs", 1, 2)]),
            ],
        )]);
        let deleted = [whole_only("missing.rs", FileChange::Deleted)];

        assert_eq!(
            problems_of(&story, &deleted),
            ["deleted file: missing.rs needs a ref without lines (step ranged)"]
        );
        assert_eq!(
            problems_of(&story, &[]),
            [
                "missing file: missing.rs (step gone)",
                "missing file: missing.rs (step ranged)"
            ]
        );
    }

    #[test]
    fn a_submodule_change_is_covered_by_a_whole_ref_or_by_other() {
        let changes = [whole_only("vendor/lib", FileChange::Modified)];
        let no_blob = |path: &str| {
            (path != "vendor/lib").then_some(BlobShape {
                lines: 100,
                binary: false,
            })
        };

        let by_code = one_step(vec![whole("vendor/lib")]);
        let mut by_other = story(Vec::new());
        by_other.other = vec![OtherChange {
            path: "vendor/lib".to_owned(),
            reason: "why".to_owned(),
        }];

        assert_eq!(
            problems_with(&by_code, &changes, no_blob),
            Vec::<String>::new()
        );
        assert_eq!(
            problems_with(&by_other, &changes, no_blob),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_backslash_is_a_legal_file_name_character() {
        let story = one_step(vec![lines("a\\b.txt", 1, 2)]);
        let changes = [changed("a\\b.txt", &[(1, 2)], &[])];

        assert_eq!(problems_of(&story, &changes), Vec::<String>::new());
    }

    #[test]
    fn lines_past_the_end_of_the_file_are_refused_for_code_and_tests() {
        let mut story = one_step(vec![lines("a.rs", 90, 9000)]);
        story.flows[0].steps[0].tests = vec![
            TestRef {
                name: "late".to_owned(),
                path: "a.rs".to_owned(),
                line: 101,
            },
            TestRef {
                name: "zero".to_owned(),
                path: "a.rs".to_owned(),
                line: 0,
            },
        ];

        assert_eq!(
            problems_of(&story, &[changed("a.rs", &[(90, 95)], &[])]),
            [
                "outside the file: a.rs line 9000 (step keep)",
                "outside the file: a.rs line 101 (test \"late\" in step keep)",
                "outside the file: a.rs line 0 (test \"zero\" in step keep)",
            ]
        );
    }

    #[test]
    fn a_range_on_a_binary_file_is_refused() {
        let story = one_step(vec![lines("image.png", 1, 1)]);

        assert_eq!(
            problems_of(&story, &[]),
            ["binary file: image.png needs a ref without lines (step keep)"]
        );
    }

    #[test]
    fn an_other_entry_must_name_a_changed_file() {
        let mut story = one_step(vec![whole("a.rs")]);
        story.other = vec![OtherChange {
            path: "Cargo.lock".to_owned(),
            reason: "Lock file".to_owned(),
        }];

        assert_eq!(
            problems_of(&story, &[changed("a.rs", &[(1, 1)], &[])]),
            ["not changed: Cargo.lock (other)"]
        );
    }

    #[test]
    fn a_file_in_other_covers_every_change_in_it() {
        let mut story = one_step(vec![whole("a.rs")]);
        story.other = vec![OtherChange {
            path: "Cargo.lock".to_owned(),
            reason: "Lock file".to_owned(),
        }];
        let changes = [
            changed("a.rs", &[(1, 5)], &[]),
            changed("Cargo.lock", &[(1, 500)], &[3]),
        ];

        assert_eq!(problems_of(&story, &changes), Vec::<String>::new());
    }

    #[test]
    fn uncovered_lines_come_as_maximal_runs() {
        let story = one_step(vec![lines("a.rs", 12, 13)]);
        let changes = [changed("a.rs", &[(10, 15), (20, 20), (21, 22)], &[])];

        assert_eq!(
            problems_of(&story, &changes),
            [
                "uncovered: a.rs 10-11",
                "uncovered: a.rs 14-15",
                "uncovered: a.rs 20-22"
            ]
        );
    }

    #[test]
    fn one_uncovered_line_has_no_dash() {
        let story = one_step(vec![lines("a.rs", 1, 1)]);

        assert_eq!(
            problems_of(&story, &[changed("a.rs", &[(1, 2)], &[])]),
            ["uncovered: a.rs 2"]
        );
    }

    #[test]
    fn overlapping_ranges_cover_what_either_holds() {
        let story = one_step(vec![lines("a.rs", 5, 12), lines("a.rs", 8, 20)]);

        assert_eq!(
            problems_of(&story, &[changed("a.rs", &[(1, 30)], &[])]),
            ["uncovered: a.rs 1-4", "uncovered: a.rs 21-30"]
        );
    }

    #[test]
    fn a_deletion_is_covered_by_a_range_that_holds_its_anchor() {
        let story = one_step(vec![lines("a.rs", 7, 8)]);
        let changes = [changed("a.rs", &[], &[8, 30])];

        assert_eq!(
            problems_of(&story, &changes),
            ["uncovered: a.rs deletion at line 30"]
        );
    }

    #[test]
    fn a_deleted_or_binary_file_needs_a_ref_without_lines() {
        let story = one_step(vec![whole("gone.rs"), lines("a.rs", 1, 3)]);
        let changes = [
            whole_only("gone.rs", FileChange::Deleted),
            whole_only("image.png", FileChange::Modified),
            whole_only("a.rs", FileChange::Modified),
        ];

        assert_eq!(
            problems_of(&story, &changes),
            [
                "uncovered: image.png (whole file)",
                "uncovered: a.rs (whole file)"
            ]
        );
    }

    #[test]
    fn findings_and_tests_do_not_cover() {
        let mut story = one_step(vec![lines("a.rs", 1, 1)]);
        story.flows[0].steps[0].tests = vec![TestRef {
            name: "works".to_owned(),
            path: "a.rs".to_owned(),
            line: 5,
        }];
        story.findings = vec![Finding {
            id: "bug".to_owned(),
            title: "Bug".to_owned(),
            body: "Body".to_owned(),
            step: None,
            code: vec![whole("a.rs"), lines("a.rs", 2, 3)],
        }];

        assert_eq!(
            problems_of(&story, &[changed("a.rs", &[(1, 3)], &[])]),
            ["uncovered: a.rs 2-3"]
        );
    }

    #[test]
    fn the_example_of_the_spec_shows_three_lines() {
        let mut story = one_step(vec![lines(
            "crates/swarm_app/src/review_model.rs",
            9000,
            9001,
        )]);
        story.flows[0].steps[0].id = "keep-anchor".to_owned();
        story.flows[0].steps[0].lane = "deamon".to_owned();
        let changes = [changed(
            "crates/swarm_daemon/src/comments.rs",
            &[(41, 46)],
            &[],
        )];

        assert_eq!(
            problems_of(&story, &changes),
            [
                "unknown lane: deamon (step keep-anchor)",
                "outside the file: crates/swarm_app/src/review_model.rs line 9001 (step keep-anchor)",
                "uncovered: crates/swarm_daemon/src/comments.rs 41-46",
            ]
        );
    }

    #[test]
    fn the_list_stops_at_a_hundred_problems_and_counts_the_rest() {
        let story = one_step(vec![whole("a.rs")]);
        let added: Vec<(u32, u32)> = (0..150)
            .map(|index| (index * 2 + 1, index * 2 + 1))
            .collect();

        let problems = problems_of(&story, &[changed("b.rs", &added, &[])]);

        assert_eq!(problems.len(), 101);
        assert_eq!(problems[100], "and 50 more");
    }

    #[test]
    fn a_path_is_asked_for_its_shape_once() {
        let story = one_step(vec![lines("a.rs", 1, 2), lines("a.rs", 3, 4)]);
        let mut asked = 0;

        check(&story, &[], &mut |_| {
            asked += 1;

            Ok(Some(BlobShape {
                lines: 10,
                binary: false,
            }))
        })
        .expect("check");

        assert_eq!(asked, 1);
    }
}
