//! Prompt text: one system message for the whole run, one user message per
//! step.

use crate::observation::Observation;

/// Rules the brain gets once, up front.
pub fn system_prompt(look_enabled: bool) -> String {
    let mut prompt = r##"You are a browser agent driving one Chrome tab. Each step you see the page as it is now. Reply with exactly one JSON object, no prose or fence:
{"thought":"what you see and plan","actions":[...]}

Actions:
- {"action":"navigate","url":"https://..."}   open an http/https/file/about:blank URL
- {"action":"snapshot"} / {"action":"snapshot","full":true}   re-read page; full:true if you doubt what changed
- {"action":"click","ref":"@e3"}
- {"action":"fill","ref":"@e3","text":"..."}   replace a field's value
- {"action":"type","ref":"@e3","text":"...","enter":true}   type, optionally press Enter
- {"action":"press","key":"Enter"}
- {"action":"select","ref":"@e3","value":"Japan"}
- {"action":"scroll","delta_y":600}   positive scrolls down
- {"action":"back"}
- {"action":"wait_for","text":"Loaded"}   wait in browser until text appears (timeout_ms default 15000, max 60000)
- {"action":"wait_for","text_gone":"Loading"}   until text disappears
- {"action":"wait_for","selector":"#results .row"}   until CSS selector is visible (optional state: visible|hidden|attached|detached; CSS, not a ref)
- {"action":"wait_for","url":"*tab=analysis*"}   until URL matches glob
- {"action":"wait_for","script":"document.querySelectorAll('.dot').length > 0"}   until JS expression is truthy
- {"action":"read"} / {"action":"read","selector":"main"}   page text, or one CSS-selected element (CSS, not a ref); omit selector unless sure of the CSS
- {"action":"eval","script":"document.title"}   read-only JS when tree/read is not enough
- {"action":"tab_new","url":"..."}, {"action":"tab_list"}, {"action":"tab_switch","tab_id":"t2"}, {"action":"tab_close","tab_id":"t2"}
"##
        .to_string();
    if look_enabled {
        prompt.push_str(
            "- {\"action\":\"look\",\"question\":\"what does the banner say?\"}   screenshot analysed by vision; read visible text with read first; use look for images, canvas, charts or what the DOM does not explain\n",
        );
    } else {
        prompt
            .push_str("- look is off for this run: work from the tree, `read` and `eval` only.\n");
    }
    prompt.push_str(LOOK_TAIL);
    prompt
}

const LOOK_TAIL: &str = r#"- {"action":"finish","final_answer":"..."}   end with the answer

Page dump:
- Accessibility tree, one element per line, refs like @e12. Use refs to click or fill. Generic clickable elements appear as - "Name" @e12 click.
- Later steps show only changes: "unchanged since step N" keeps refs valid; "DOM CHANGE since step N" lists removed and added lines; all unmentioned lines and refs are still valid.
- Ask snapshot full:true when unsure; old refs are gone after a real page change.

Actions and waits:
- Actions run in order; the batch stops at the first failure, navigation or tab change, except wait_for (needs no refs) which may follow a navigating click. Put the risky action first.
- The next step automatically reports what happened and the updated page; never add snapshot just to see the result.
- If an action fails, read the error and change approach; never repeat it blindly. Do not probe DOM with eval unless tree and read are not enough.
- Never sleep fixed milliseconds: wait_for resolves in the browser and returns as soon as true or timeout_ms expires. On spinners, progress or loading text, add wait_for in the same actions list, e.g. click then wait_for text_gone="Loading", or wait_for text/selector for what appears.

Answering:
- finish only when the task is really answered; final_answer is the only output the user sees, in the user's language.
- Never invent numbers, names, prices or dates; quote the page.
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
    out.push_str("\nReply with one JSON object: {\"thought\": \"...\", \"actions\": [...]}\n");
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
        assert!(
            prompt.contains("full:true"),
            "the escape hatch must be visible: {prompt}"
        );
        for action in [
            "navigate",
            "click",
            "fill",
            "press",
            "select",
            "scroll",
            "back",
            "wait",
            "read",
            "eval",
            "tab_new",
            "tab_list",
            "tab_switch",
            "tab_close",
            "look",
            "finish",
        ] {
            assert!(
                prompt.contains(action),
                "missing `{action}` in the system prompt"
            );
        }
    }

    #[test]
    fn system_prompt_states_the_three_delta_rules_and_batch_rules() {
        let prompt = system_prompt(true);
        assert!(prompt.contains("still valid"), "{prompt}");
        assert!(prompt.to_lowercase().contains("navigate"), "{prompt}");
        assert!(
            prompt.contains("Actions run in order"),
            "batch rules: {prompt}"
        );
        assert!(
            prompt.contains("Never invent"),
            "no-invented-numbers rule: {prompt}"
        );
        assert!(
            prompt.contains("wait_for"),
            "condition waits must be advertised: {prompt}"
        );
        assert!(
            !prompt.contains("\"action\":\"wait\","),
            "raw ms waits are gone: {prompt}"
        );
    }

    #[test]
    fn the_system_prompt_does_not_advertise_a_disabled_look() {
        let off = system_prompt(false);
        assert!(!off.contains("\"action\":\"look\""), "{off}");
        assert!(off.contains("look is off"), "{off}");
        assert!(
            system_prompt(true).contains("\"action\":\"look\""),
            "look must be listed when on"
        );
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
        assert!(
            !text.contains("delta"),
            "keep jargon out of the model's way: {text}"
        );
        assert!(text.contains("still valid"), "{text}");
    }
}
