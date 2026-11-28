//! Claude Code's SDK protocol: the prompt and the owner's answers go to the session's stdin as
//! JSON lines, and a tool call that needs a permission comes on its stdout as a
//! `control_request`. A session can then ask the owner a question halfway and go on with the
//! answer in the same session.

use serde_json::{json, Map, Value};

/// After `-p` without a prompt: the prompt comes on stdin, the permission requests on stdout.
pub const ARGUMENTS: [&str; 4] = ["--input-format", "stream-json", "--permission-prompt-tool", "stdio"];

const QUESTION_TOOL: &str = "AskUserQuestion";

/// Claude Code's own separator in a multi-select answer (unchecked: capture 3 answered one label).
const MANY_SEPARATOR: &str = ", ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub text: String,
    pub header: String,
    pub choices: Vec<Choice>,
    /// The owner can pick several choices.
    pub many: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// AskUserQuestion: its questions, and its input, which goes back with the answers.
    Ask { id: String, questions: Vec<Question>, input: Value },
    /// Another tool call that needs a permission.
    Tool { id: String, name: String },
    /// A request this program does not handle.
    Other { id: String },
}

/// The request the SDK sends first.
pub fn initialize() -> String {
    let request = json!({"subtype": "initialize", "hooks": null});
    line(&json!({"type": "control_request", "request_id": "init-1", "request": request}))
}

pub fn user_message(text: &str) -> String {
    let content = json!([{"type": "text", "text": text}]);
    let message = json!({"role": "user", "content": content});
    line(&json!({"type": "user", "session_id": "", "message": message, "parent_tool_use_id": null}))
}

/// None for an event that is no request, or one without an id, which cannot be answered.
pub fn request_of(event: &Map<String, Value>) -> Option<Request> {
    let kind = event.get("type").and_then(Value::as_str);
    if kind != Some("control_request") {
        return None;
    }
    let id = event.get("request_id").and_then(Value::as_str)?.to_string();
    let empty = Value::Null;
    let request = event.get("request").unwrap_or(&empty);
    let subtype = request.get("subtype").and_then(Value::as_str);
    if subtype != Some("can_use_tool") {
        return Some(Request::Other { id });
    }
    let name = text_at(request, "tool_name");
    if name != QUESTION_TOOL {
        return Some(Request::Tool { id, name });
    }
    let input = request.get("input").cloned().unwrap_or_else(|| json!({}));
    let questions = questions_of(&input);
    Some(Request::Ask { id, questions, input })
}

/// The tool goes on with its input and the owner's answers, keyed by question.
pub fn allowed(id: &str, input: &Value, answers: &[(String, String)]) -> String {
    let mut updated = match input {
        Value::Object(fields) => fields.clone(),
        _ => Map::new(),
    };
    let mut keyed = Map::new();
    for (question, answer) in answers {
        keyed.insert(question.clone(), Value::from(answer.as_str()));
    }
    updated.insert("answers".to_string(), Value::Object(keyed));
    let decision = json!({"behavior": "allow", "updatedInput": updated});
    success(id, decision)
}

pub fn denied(id: &str, message: &str) -> String {
    let decision = json!({"behavior": "deny", "message": message});
    success(id, decision)
}

/// Every request gets an answer, or the session waits for it forever.
pub fn unhandled(id: &str) -> String {
    let response = json!({"subtype": "error", "request_id": id, "error": "claude-shield does not handle this request"});
    line(&json!({"type": "control_response", "response": response}))
}

/// What Claude reads when a run refuses a tool, as `-p` refuses it.
pub fn refusal(tool: &str) -> String {
    format!(
        "This claude-shield run does not allow {tool} here. Do it another way, or list it under \
         \"## Needs you\" in .claude-shield/HANDOFF.md and end your turn."
    )
}

/// The answer Claude gets: the label of the choice whose number was typed, the labels of
/// several ("1,3") when the question takes several, else the owner's own words. None when
/// nothing was typed.
pub fn answer_of(question: &Question, typed: &str) -> Option<String> {
    let trimmed = typed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let picked = picked_choices(question, trimmed);
    let Some(numbers) = picked else {
        return Some(trimmed.to_string());
    };
    let labels: Vec<&str> = numbers.iter().map(|number| question.choices[*number].label.as_str()).collect();
    Some(labels.join(MANY_SEPARATOR))
}

/// The indexes of the choices typed, in the order typed; None when the text is not only choice
/// numbers, or names several for a question that takes one.
fn picked_choices(question: &Question, typed: &str) -> Option<Vec<usize>> {
    let parts = typed.split(|character: char| character == ',' || character.is_whitespace());
    let mut picked = Vec::new();
    for part in parts.filter(|part| !part.is_empty()) {
        let number: usize = part.parse().ok()?;
        let in_range = number >= 1 && number <= question.choices.len();
        if !in_range {
            return None;
        }
        let index = number - 1;
        if !picked.contains(&index) {
            picked.push(index);
        }
    }
    let several = picked.len() > 1;
    if several && !question.many {
        return None;
    }
    Some(picked)
}

fn questions_of(input: &Value) -> Vec<Question> {
    let listed = input.get("questions").and_then(Value::as_array);
    let Some(listed) = listed else {
        return Vec::new();
    };
    let mut questions = Vec::new();
    for item in listed {
        let text = text_at(item, "question");
        if text.trim().is_empty() {
            continue;
        }
        let header = text_at(item, "header");
        let choices = choices_of(item);
        let many = item.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
        questions.push(Question { text, header, choices, many });
    }
    questions
}

fn choices_of(question: &Value) -> Vec<Choice> {
    let listed = question.get("options").and_then(Value::as_array);
    let Some(listed) = listed else {
        return Vec::new();
    };
    let mut choices = Vec::new();
    for item in listed {
        let label = text_at(item, "label");
        if label.trim().is_empty() {
            continue;
        }
        let description = text_at(item, "description");
        choices.push(Choice { label, description });
    }
    choices
}

fn success(id: &str, decision: Value) -> String {
    let response = json!({"subtype": "success", "request_id": id, "response": decision});
    line(&json!({"type": "control_response", "response": response}))
}

fn text_at(value: &Value, key: &str) -> String {
    let text = value.get(key).and_then(Value::as_str);
    text.unwrap_or("").to_string()
}

fn line(value: &Value) -> String {
    format!("{value}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(text: &str) -> Map<String, Value> {
        serde_json::from_str(text).unwrap()
    }

    fn parsed(text: &str) -> Value {
        assert!(text.ends_with('\n'), "{text:?}");
        assert_eq!(text.matches('\n').count(), 1, "{text:?}");
        serde_json::from_str(text.trim_end()).unwrap()
    }

    fn color_question(many: bool) -> Question {
        let choice = |label: &str| Choice { label: label.to_string(), description: String::new() };
        Question {
            text: "Which color?".to_string(),
            header: "Color".to_string(),
            choices: vec![choice("red"), choice("green"), choice("blue")],
            many,
        }
    }

    /// The line capture 3 received, its ids shortened.
    const ASK_LINE: &str = r#"{"type":"control_request","request_id":"r-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","display_name":"AskUserQuestion","input":{"questions":[{"question":"Which color do you prefer?","header":"Color","options":[{"label":"red","description":"Warm"},{"label":"blue","description":"Cool"}],"multiSelect":false}]},"tool_use_id":"t-1"}}"#;

    #[test]
    fn the_first_lines_are_the_sdk_ones() {
        let init = parsed(&initialize());
        assert_eq!(init["type"], "control_request");
        assert_eq!(init["request"]["subtype"], "initialize");
        let user = parsed(&user_message("fix \"it\"\nnow"));
        assert_eq!(user["type"], "user");
        assert_eq!(user["message"]["role"], "user");
        assert_eq!(user["message"]["content"][0]["text"], "fix \"it\"\nnow");
        assert_eq!(user["parent_tool_use_id"], Value::Null);
    }

    #[test]
    fn a_question_request_gives_its_questions_and_input() {
        let request = request_of(&event(ASK_LINE)).unwrap();
        let Request::Ask { id, questions, input } = request else {
            panic!("not a question: {request:?}");
        };
        assert_eq!(id, "r-1");
        assert_eq!(questions.len(), 1);
        let question = &questions[0];
        assert_eq!(question.text, "Which color do you prefer?");
        assert_eq!(question.header, "Color");
        assert!(!question.many);
        let labels: Vec<&str> = question.choices.iter().map(|choice| choice.label.as_str()).collect();
        assert_eq!(labels, ["red", "blue"]);
        assert_eq!(question.choices[1].description, "Cool");
        assert_eq!(input["questions"][0]["header"], "Color");
    }

    #[test]
    fn other_requests_are_named_and_events_are_not_requests() {
        let bash = r#"{"type":"control_request","request_id":"r-2","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"git push"}}}"#;
        let expected = Request::Tool { id: "r-2".to_string(), name: "Bash".to_string() };
        assert_eq!(request_of(&event(bash)), Some(expected));
        let hook = r#"{"type":"control_request","request_id":"r-3","request":{"subtype":"hook_callback"}}"#;
        assert_eq!(request_of(&event(hook)), Some(Request::Other { id: "r-3".to_string() }));
        let no_id = r#"{"type":"control_request","request":{"subtype":"can_use_tool","tool_name":"Bash"}}"#;
        assert_eq!(request_of(&event(no_id)), None);
        let init = r#"{"type":"system","subtype":"init","session_id":"s"}"#;
        assert_eq!(request_of(&event(init)), None);
    }

    #[test]
    fn a_question_without_text_is_left_out() {
        let line = r#"{"type":"control_request","request_id":"r","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":" ","options":[]},{"question":"Go on?","options":[{"label":""},{"label":"yes"}]}]}}}"#;
        let Some(Request::Ask { questions, .. }) = request_of(&event(line)) else {
            panic!("not a question");
        };
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].text, "Go on?");
        assert_eq!(questions[0].choices.len(), 1);
    }

    #[test]
    fn an_allowed_question_sends_back_its_input_and_the_answers() {
        let Some(Request::Ask { id, input, .. }) = request_of(&event(ASK_LINE)) else {
            panic!("not a question");
        };
        let answers = vec![("Which color do you prefer?".to_string(), "blue".to_string())];
        let response = parsed(&allowed(&id, &input, &answers));
        assert_eq!(response["type"], "control_response");
        assert_eq!(response["response"]["subtype"], "success");
        assert_eq!(response["response"]["request_id"], "r-1");
        let decision = &response["response"]["response"];
        assert_eq!(decision["behavior"], "allow");
        assert_eq!(decision["updatedInput"]["questions"], input["questions"]);
        assert_eq!(decision["updatedInput"]["answers"]["Which color do you prefer?"], "blue");
    }

    #[test]
    fn a_denial_and_an_error_answer_their_request() {
        let response = parsed(&denied("r-2", &refusal("Bash")));
        assert_eq!(response["response"]["request_id"], "r-2");
        assert_eq!(response["response"]["response"]["behavior"], "deny");
        let message = response["response"]["response"]["message"].as_str().unwrap();
        assert!(message.contains("does not allow Bash"), "{message}");
        assert!(message.contains("## Needs you"), "{message}");
        let error = parsed(&unhandled("r-3"));
        assert_eq!(error["response"]["subtype"], "error");
        assert_eq!(error["response"]["request_id"], "r-3");
    }

    #[test]
    fn a_number_picks_its_choice() {
        let question = color_question(false);
        assert_eq!(answer_of(&question, "2").as_deref(), Some("green"));
        assert_eq!(answer_of(&question, " 3 \r").as_deref(), Some("blue"));
    }

    #[test]
    fn several_numbers_pick_several_choices_only_when_allowed() {
        let many = color_question(true);
        assert_eq!(answer_of(&many, "1,3").as_deref(), Some("red, blue"));
        assert_eq!(answer_of(&many, "3, 1 3").as_deref(), Some("blue, red"));
        let one = color_question(false);
        assert_eq!(answer_of(&one, "1,3").as_deref(), Some("1,3"));
    }

    #[test]
    fn anything_else_is_the_owners_own_words() {
        let question = color_question(true);
        assert_eq!(answer_of(&question, "  a dark purple ").as_deref(), Some("a dark purple"));
        assert_eq!(answer_of(&question, "4").as_deref(), Some("4"));
        assert_eq!(answer_of(&question, "0").as_deref(), Some("0"));
        assert_eq!(answer_of(&question, "1, two").as_deref(), Some("1, two"));
        assert_eq!(answer_of(&question, " \t"), None);
    }
}
