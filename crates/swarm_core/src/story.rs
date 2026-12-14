//! The check of a posted review story against the changes of its task (ADR 0013).
//!
//! The checks name problems in the words the agent sees, one line each.

use std::collections::{HashMap, HashSet};

use swarm_protocol::FileChange;
use swarm_protocol::story::{STORY_BYTES, STORY_FLOWS, STORY_LANES, STORY_STEPS_PER_FLOW, Story};

use crate::Error;
use crate::git::{BlobShape, ChangedLines};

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
    let mut whole: HashSet<&str> = HashSet::new();
    let mut ranges: HashMap<&str, Vec<(u32, u32)>> = HashMap::new();

    for (found, _) in refs
        .iter()
        .zip(usable)
        .filter(|(found, usable)| **usable && found.covers)
    {
        match found.target {
            Target::Whole => {
                whole.insert(found.path);
            }
            Target::Range(first, last) => ranges.entry(found.path).or_default().push((first, last)),
            Target::Line(_) => {}
        }
    }
    for covers in ranges.values_mut() {
        covers.sort_unstable();
    }

    for file in changes {
        if whole.contains(file.path.as_str()) {
            continue;
        }
        if file.whole_only {
            problems.push(format!("uncovered: {} (whole file)", file.path));

            continue;
        }

        let covers = ranges
            .get(file.path.as_str())
            .map_or(&[][..], Vec::as_slice);

        let mut runs: Vec<(u32, u32)> = Vec::new();
        for range in &file.added {
            for (first, last) in uncovered_parts(*range, covers) {
                match runs.last_mut() {
                    Some(run) if first <= run.1.saturating_add(1) => run.1 = run.1.max(last),
                    _ => runs.push((first, last)),
                }
            }
        }
        for (first, last) in runs {
            if first == last {
                problems.push(format!("uncovered: {} {first}", file.path));
            } else {
                problems.push(format!("uncovered: {} {first}-{last}", file.path));
            }
        }

        for line in &file.deletions {
            if !covers
                .iter()
                .any(|(first, last)| (first..=last).contains(&line))
            {
                problems.push(format!("uncovered: {} deletion at line {line}", file.path));
            }
        }
    }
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
