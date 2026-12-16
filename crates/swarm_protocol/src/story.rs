//! A review story: JSON that an agent posts for the Merged diff of a task (ADR 0013).
//!
//! `swarm story schema` prints [`story_schema`], and the daemon checks a posted story
//! against the diff.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::NotInStory;

/// The largest story JSON, in bytes.
pub const STORY_BYTES: usize = 1 << 20;

/// The most lanes of a story.
pub const STORY_LANES: usize = 8;

/// The most flows of a story.
pub const STORY_FLOWS: usize = 30;

/// The most steps of a flow.
pub const STORY_STEPS_PER_FLOW: usize = 50;

/// The longest title of the story, a step or a finding, in characters. A step comment
/// carries the title, so a longer one could not be commented on.
pub const STORY_TITLE_CHARS: usize = 200;

/// The most code refs of a step or a finding.
pub const STORY_CODE_REFS: usize = 50;

/// The most path bytes of the code refs of one step or finding together, so that the
/// escaped paths, the title and a longest body still fit in one comment message.
pub const STORY_CODE_PATH_BYTES: usize = 6 << 10;

/// The longest path of a code ref, in bytes.
pub const STORY_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Story {
    pub title: String,
    /// Markdown: what the change does as a whole.
    pub overview: String,
    pub lanes: Vec<Lane>,
    pub flows: Vec<Flow>,
    #[serde(default)]
    pub other: Vec<OtherChange>,
    #[serde(default)]
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lane {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub id: String,
    pub title: String,
    /// The id of one of the story's lanes.
    pub lane: String,
    #[serde(default)]
    pub depth: u8,
    #[serde(default)]
    pub symbols: Vec<String>,
    /// Markdown.
    pub what: String,
    pub code: Vec<CodeRef>,
    #[serde(default)]
    pub tests: Vec<TestRef>,
}

/// A path and an inclusive line range on the new side. Without `lines` it is the whole
/// file. It travels in binary frames, so no field may be skipped when written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeRef {
    pub path: String,
    #[serde(default)]
    pub lines: Option<[u32; 2]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestRef {
    pub name: String,
    pub path: String,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherChange {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub id: String,
    pub title: String,
    /// Markdown.
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default)]
    pub code: Vec<CodeRef>,
}

fn text(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn title(description: &str) -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": STORY_TITLE_CHARS,
        "description": description
    })
}

fn code_ref_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "maxLength": STORY_PATH_BYTES,
                "description": "A path in the repository, relative to its root."
            },
            "lines": {
                "type": "array",
                "description": "An inclusive line range on the new side. Leave it out for the whole file; deleted, binary and mode-only files need that.",
                "items": { "type": "integer", "minimum": 1 },
                "minItems": 2,
                "maxItems": 2
            }
        },
        "description": "A path in the repository and an inclusive line range on the new side. Leave out lines for the whole file; deleted, binary and mode-only files need that."
    })
}

fn step_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "title", "lane", "what", "code"],
        "properties": {
            "id": text("The id of the step. Unique in the whole story."),
            "title": title("What the step does, in a few words. 1 to 200 characters."),
            "lane": text("The id of the lane the code runs in."),
            "depth": {
                "type": "integer",
                "minimum": 0,
                "maximum": 255,
                "description": "The call depth. It sets the indent."
            },
            "symbols": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Names of the functions and types of the step."
            },
            "what": text("Markdown: what happens and why it matters."),
            "code": {
                "type": "array",
                "minItems": 1,
                "maxItems": STORY_CODE_REFS,
                "items": code_ref_schema(),
                "description": "The code of the step. 1 to 50 refs; the paths together at most 6 KiB."
            },
            "tests": {
                "type": "array",
                "description": "Tests that cover the step. Optional.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name", "path", "line"],
                    "properties": {
                        "name": text("The name of the test."),
                        "path": text("The file of the test."),
                        "line": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "The line of the test in its file."
                        }
                    }
                }
            }
        }
    })
}

/// What `story get` answers: the stored story and what is out of date in it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StoryGot {
    pub story: Value,
    /// The ids of the stale steps.
    pub out_of_date: Vec<String>,
    pub not_in_story: Vec<NotInStory>,
}

/// The line `Out of date: …` of a refresh. `budget` cuts the list, so a line stays short;
/// `None` keeps every item.
pub fn out_of_date_line(steps: &[String], budget: Option<usize>) -> String {
    format!(
        "Out of date: {}",
        joined(
            steps.iter().cloned(),
            budget.map(|bytes| bytes.saturating_sub(13))
        )
    )
}

/// The line `Not in story: …` of a refresh: `"path":a-b` for a range and `"path"` for
/// a whole file.
pub fn not_in_story_line(files: &[NotInStory], budget: Option<usize>) -> String {
    let items = files.iter().flat_map(|file| {
        let path = &file.path;
        let items: Vec<String> = if file.lines.is_empty() {
            vec![format!("\"{path}\"")]
        } else {
            file.lines
                .iter()
                .map(|(first, last)| format!("\"{path}\":{first}-{last}"))
                .collect()
        };

        items
    });

    format!(
        "Not in story: {}",
        joined(items, budget.map(|bytes| bytes.saturating_sub(14)))
    )
}

/// The items joined by `, `, or `none`. A list over `budget` bytes ends in `, …`.
fn joined(items: impl IntoIterator<Item = String>, budget: Option<usize>) -> String {
    const CUT: &str = ", …";

    let mut text = String::new();
    let mut items = items.into_iter().peekable();
    if items.peek().is_none() {
        return "none".to_owned();
    }

    while let Some(item) = items.next() {
        let separator = if text.is_empty() { "" } else { ", " };
        let used = text.len() + separator.len() + item.len();
        let room = budget.is_none_or(|budget| {
            let reserve = if items.peek().is_some() { CUT.len() } else { 0 };

            used + reserve <= budget
        });

        if !room {
            text.push_str(if text.is_empty() { "…" } else { CUT });

            return text;
        }
        text.push_str(separator);
        text.push_str(&item);
    }

    text
}

/// The JSON Schema of [`Story`]. Written by hand, and a test keeps it in step with the
/// types.
pub fn story_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Review story",
        "type": "object",
        "additionalProperties": false,
        "required": ["title", "overview", "lanes", "flows"],
        "properties": {
            "title": title("The title of the story. 1 to 200 characters."),
            "overview": text("Markdown: what the change does as a whole."),
            "lanes": {
                "type": "array",
                "maxItems": STORY_LANES,
                "description": "The parts of the repository that the code runs in, in the order they show. At most 8 lanes.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "label"],
                    "properties": {
                        "id": text("The id of the lane. Unique in the story."),
                        "label": text("A short name of one or two words, such as Server or Viewer.")
                    }
                }
            },
            "flows": {
                "type": "array",
                "maxItems": STORY_FLOWS,
                "description": "One per entry point, such as a request, a job, a command or a user action. At most 30 flows.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "title", "summary", "steps"],
                    "properties": {
                        "id": text("The id of the flow. Unique in the story."),
                        "title": text("The entry point, in a few words."),
                        "summary": text("Markdown: what the flow does."),
                        "steps": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": STORY_STEPS_PER_FLOW,
                            "description": "In call order. At most 50 steps.",
                            "items": step_schema()
                        }
                    }
                }
            },
            "other": {
                "type": "array",
                "description": "Changes that belong to no flow, each with a short reason. A file here counts as covered.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path", "reason"],
                    "properties": {
                        "path": text("A changed path in the repository."),
                        "reason": text("Why the change belongs to no flow.")
                    }
                }
            },
            "findings": {
                "type": "array",
                "description": "Possible problems. step and code are optional.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "title", "body"],
                    "properties": {
                        "id": text("The id of the finding. Unique in the story."),
                        "title": title("The problem, in a few words. 1 to 200 characters."),
                        "body": text("Markdown: the problem and why it matters."),
                        "step": text("The id of the step the finding belongs to."),
                        "code": {
                            "type": "array",
                            "maxItems": STORY_CODE_REFS,
                            "items": code_ref_schema(),
                            "description": "The code the finding points to. At most 50 refs; the paths together at most 6 KiB."
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"{
      "title": "Review comments",
      "overview": "Markdown: what the change does as a whole.",
      "lanes": [
        { "id": "app", "label": "App" },
        { "id": "daemon", "label": "Daemon" },
        { "id": "store", "label": "Store" }
      ],
      "flows": [
        {
          "id": "comment-on-line",
          "title": "The user comments on a line",
          "summary": "The comment box opens under the line.",
          "steps": [
            {
              "id": "keep-anchor",
              "title": "Keep the line's text and its neighbors as the anchor",
              "lane": "app",
              "depth": 1,
              "symbols": ["review_model::anchor_for", "CommentAnchor"],
              "what": "- The anchor keeps the lines before and after, so a moved line can be found again.",
              "code": [
                { "path": "crates/swarm_app/src/review_model.rs", "lines": [826, 838] }
              ],
              "tests": [
                {
                  "name": "an anchor holds the line and its neighbors on its side",
                  "path": "crates/swarm_app/src/review_model.rs",
                  "line": 2624
                }
              ]
            }
          ]
        }
      ],
      "other": [{ "path": "Cargo.lock", "reason": "Lock file" }],
      "findings": [
        {
          "id": "same-text-lines",
          "title": "Lines with the same text",
          "body": "Two lines with the same text can share an anchor.",
          "step": "keep-anchor",
          "code": [{ "path": "crates/swarm_app/src/review_model.rs", "lines": [831, 836] }]
        }
      ]
    }"#;

    fn maximal() -> Value {
        serde_json::from_str(EXAMPLE).expect("example is JSON")
    }

    #[test]
    fn the_example_of_the_spec_parses() {
        let story: Story = serde_json::from_str(EXAMPLE).expect("parses");

        assert_eq!(story.flows[0].steps[0].code[0].lines, Some([826, 838]));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let mut value = maximal();
        value["flows"][0]["steps"][0]["extra"] = json!(1);

        assert!(serde_json::from_value::<Story>(value).is_err());
    }

    /// Every object of `value` with the pointer of each key and the schema of the object.
    fn walk<'a>(
        value: &'a Value,
        schema: &'a Value,
        pointer: &str,
        out: &mut Vec<(String, &'a Value, &'a Value)>,
    ) {
        match value {
            Value::Object(object) => {
                for (key, child) in object {
                    let child_schema = &schema["properties"][key];
                    assert!(!child_schema.is_null(), "no schema for {pointer}/{key}");

                    out.push((format!("{pointer}/{key}"), value, schema));
                    walk(child, child_schema, &format!("{pointer}/{key}"), out);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    walk(child, &schema["items"], &format!("{pointer}/{index}"), out);
                }
            }
            _ => {}
        }
    }

    fn maximal_story_value() -> Value {
        // The example sets every optional field once, in every kind of object.
        let story: Story = serde_json::from_value(maximal()).expect("parses");

        serde_json::to_value(story).expect("serializes")
    }

    #[test]
    fn the_schema_lists_the_keys_of_every_object() {
        let value = maximal_story_value();
        let schema = story_schema();
        let mut keys = Vec::new();
        walk(&value, &schema, "", &mut keys);

        let mut seen = std::collections::HashSet::new();
        for (_, object, object_schema) in &keys {
            if !seen.insert(std::ptr::from_ref(*object)) {
                continue;
            }
            let mut in_value: Vec<&String> = object.as_object().expect("object").keys().collect();
            let mut in_schema: Vec<&String> = object_schema["properties"]
                .as_object()
                .expect("properties")
                .keys()
                .collect();
            in_value.sort();
            in_schema.sort();

            assert_eq!(in_value, in_schema, "{object_schema}");
        }
    }

    #[test]
    fn the_schema_requires_the_keys_without_a_default() {
        let value = maximal_story_value();
        let schema = story_schema();
        let mut keys = Vec::new();
        walk(&value, &schema, "", &mut keys);

        for (pointer, _, object_schema) in keys {
            let (parent, key) = pointer.rsplit_once('/').expect("pointer");
            let mut without = value.clone();
            without
                .pointer_mut(parent)
                .and_then(Value::as_object_mut)
                .expect("parent")
                .remove(key);

            let needed = serde_json::from_value::<Story>(without).is_err();
            let listed = object_schema["required"]
                .as_array()
                .expect("required")
                .contains(&json!(key));

            assert_eq!(needed, listed, "{pointer}");
        }
    }

    #[test]
    fn the_out_of_date_line_lists_the_ids_or_none() {
        let ids = ["a".to_owned(), "b".to_owned()];

        assert_eq!(out_of_date_line(&ids, None), "Out of date: a, b");
        assert_eq!(out_of_date_line(&[], None), "Out of date: none");
    }

    #[test]
    fn the_not_in_story_line_names_ranges_and_whole_files() {
        let files = [
            NotInStory {
                path: "a.rs".to_owned(),
                lines: vec![(3, 5), (9, 9)],
            },
            NotInStory {
                path: "b.rs".to_owned(),
                lines: Vec::new(),
            },
        ];

        assert_eq!(
            not_in_story_line(&files, None),
            "Not in story: \"a.rs\":3-5, \"a.rs\":9-9, \"b.rs\""
        );
        assert_eq!(not_in_story_line(&[], None), "Not in story: none");
    }

    #[test]
    fn a_list_over_its_budget_ends_in_an_ellipsis() {
        let ids: Vec<String> = (0..100).map(|number| format!("step-{number}")).collect();

        let line = out_of_date_line(&ids, Some(60));

        assert!(line.len() <= 60, "{line}");
        assert!(line.ends_with(", …"), "{line}");
    }
}
