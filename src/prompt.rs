//! Prompt text: one system message for the whole run, one user message per
//! step.

use crate::observation::Observation;

/// Rules the brain gets once, up front.
pub fn system_prompt(look_enabled: bool) -> String {
    let mut prompt = r#"You are a browser agent driving one Chrome tab. You work in steps: each step you get
the page as it is now, and you answer with the actions to run next.

Reply with exactly one JSON object, no prose and no code fence:
{"thought": "one or two sentences about what you see and plan", "actions": [ ... ]}

Actions, one object each:
- {"action":"navigate","url":"https://..."}   open a URL (http, https, file or about:blank)
- {"action":"snapshot"} or {"action":"snapshot","full":true}   re-read the page; full:true when you doubt which lines changed
- {"action":"click","ref":"@e3"}
- {"action":"fill","ref":"@e3","text":"..."}   replace the value of a field
- {"action":"type","ref":"@e3","text":"...","enter":true}   type into a field, optionally press Enter
- {"action":"press","key":"Enter"}
- {"action":"select","ref":"@e3","value":"Japan"}
- {"action":"scroll","delta_y":600}   positive scrolls down
- {"action":"back"}
- {"action":"wait","ms":500}
- {"action":"read"} or {"action":"read","selector":"main"}   text of the page or of one element
- {"action":"eval","script":"document.title"}   read-only script, use it when the DOM is not enough
- {"action":"tab_new","url":"https://..."}, {"action":"tab_list"}, {"action":"tab_switch","tab_id":"t2"}, {"action":"tab_close","tab_id":"t2"}
"#
        .to_string();
    if look_enabled {
        prompt.push_str(
            "- {\"action\":\"look\",\"question\":\"what does the banner say?\"}   a screenshot analysed by a separate vision model; use it for images, canvas, charts, or when the page plainly shows something the DOM does not explain\n",
        );
    } else {
        prompt.push_str(
            "- look is switched off for this run: work from the tree, `read` and `eval` only.\n",
        );
    }
    prompt.push_str(LOOK_TAIL);
    prompt
}

const LOOK_TAIL: &str = r#"- {"action":"finish","final_answer":"..."}   end the run with the answer

Reading the page dump:
- A page dump is an accessibility tree, one element per line, and every element carries its ref, e.g. [ref=e12]. Refs are the only way to click or fill.
- Later steps show only what changed: "unchanged since step N" means every ref from step N still works. "DOM CHANGE since step N" lists the lines that were removed and the lines that were added; every line it does not mention is unchanged and its refs are still valid.
- Ask for the whole tree whenever you are unsure: {"action":"snapshot","full":true}. After a navigation, a backwards move or a tab switch the next dump is full anyway, and old refs are gone.

Running actions:
- Run one action at a time in the order you write them; the batch stops at the first failure, at any navigation and at any tab change. Anything after that point is dropped, and the next step tells you what happened plus the new page dump.
- Put the risky action first, read the result, then decide the next one.
- If an action fails, read the error; do not repeat the same action blindly. Change the approach, take a full snapshot, or use look.

Answering:
- finish only when the question is really answered; the final answer is the entire output the user sees. Write it in the user's language.
- You must not invent numbers, names, prices or dates. Quote the page.
"#;

/// Per-step block: results of the previous actions, then the page as it is now.
pub fn build_user_prompt(
    step: usize,
    obs: &Observation,
    previous_prompt_step: Option<usize>,
    action_results: &[String],
) -> String {
    let mut out = String::new();
    if !action_results.is_empty() {
        out.push_str("WHAT YOUR LAST ACTIONS DID:\n");
        for result in action_results {
            out.push_str("- ");
            out.push_str(result);
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(&format!("STEP {step}\n"));
    out.push_str(&obs.render_for_prompt(previous_prompt_step));
    out.push_str(
        "\nReply with one JSON object: {\"thought\": \"...\", \"actions\": [...]}\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::{TabInfo, TreeDelta};

    fn obs(delta: TreeDelta, tree: Vec<String>) -> Observation {
        Observation {
            url: "https://example.com/".to_string(),
            title: "Example".to_string(),
            tabs: vec![TabInfo {
                id: "t1".to_string(),
                title: "Example".to_string(),
                url: "https://example.com/".to_string(),
                active: true,
            }],
            delta,
            tree,
            removed: Vec::new(),
            note: None,
        }
    }

    #[test]
    fn system_prompt_lists_the_actions_including_a_full_snapshot() {
        let prompt = system_prompt(true);
        assert!(prompt.contains("snapshot"), "{prompt}");
        assert!(prompt.contains("full:true"), "the escape hatch must be visible: {prompt}");
        for action in [
            "navigate", "click", "fill", "press", "select", "scroll", "back", "wait", "read",
            "eval", "tab_new", "tab_list", "tab_switch", "tab_close", "look", "finish",
        ] {
            assert!(prompt.contains(action), "missing `{action}` in the system prompt");
        }
    }

    #[test]
    fn system_prompt_states_the_three_delta_rules_and_batch_rules() {
        let prompt = system_prompt(true);
        assert!(prompt.contains("still valid"), "{prompt}");
        assert!(prompt.to_lowercase().contains("navigate"), "{prompt}");
        assert!(prompt.contains("one action"), "batch rules: {prompt}");
        assert!(prompt.contains("must not invent"), "no-invented-numbers rule: {prompt}");
    }

    #[test]
    fn the_system_prompt_does_not_advertise_a_disabled_look() {
        let off = system_prompt(false);
        assert!(!off.contains("\"action\":\"look\""), "{off}");
        assert!(off.contains("look is switched off"), "{off}");
        assert!(system_prompt(true).contains("\"action\":\"look\""), "look must be listed when on");
    }

    #[test]
    fn user_prompt_carries_the_results_of_the_last_actions() {
        let text = build_user_prompt(
            3,
            &obs(TreeDelta::Unchanged, vec!["- link [ref=e1]".to_string()]),
            Some(2),
            &["click @e1 -> ok".to_string()],
        );
        assert!(text.contains("click @e1 -> ok"), "{text}");
        assert!(text.contains("STEP 3"), "{text}");
        assert!(text.contains("unchanged since step 2"), "{text}");
    }

    #[test]
    fn user_prompt_explains_a_hunk_without_jargon() {
        let text = build_user_prompt(
            2,
            &obs(
                TreeDelta::Hunk {
                    start_line: 0,
                    delete_count: 1,
                    lines: vec!["- button \"Go\" [ref=e4]".to_string()],
                },
                vec!["- button \"Go\" [ref=e4]".to_string()],
            ),
            Some(1),
            &[],
        );
        assert!(text.contains("DOM CHANGE since step 1"), "{text}");
        assert!(!text.contains("delta"), "keep jargon out of the model's way: {text}");
        assert!(text.contains("still valid"), "{text}");
    }
}
