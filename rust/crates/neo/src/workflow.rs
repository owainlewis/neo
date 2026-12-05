//! The visible workflow checklist and the tool that drives it. Port of
//! `internal/workflow`.
//!
//! The tool validates the model's request and forwards it as an [`Event`]; the
//! UI owns the checklist state. Only the interactive UI registers this tool.

use neo_base::BoxFuture;
use neo_llm::{Input, ToolSpec};
use neo_tools::{Tool, ToolCtx, ToolError};
use serde_json::{json, Value};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Item {
    pub id: String,
    pub text: String,
    pub status: Status,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct State {
    pub title: String,
    pub items: Vec<Item>,
}

/// What the model asked the checklist to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Create,
    Start,
    Complete,
    Fail,
    Skip,
    Clear,
}

impl Action {
    const ALL: [Action; 6] = [
        Action::Create,
        Action::Start,
        Action::Complete,
        Action::Fail,
        Action::Skip,
        Action::Clear,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Action::Create => "create",
            Action::Start => "start",
            Action::Complete => "complete",
            Action::Fail => "fail",
            Action::Skip => "skip",
            Action::Clear => "clear",
        }
    }

    fn parse(text: &str) -> Option<Action> {
        Action::ALL
            .into_iter()
            .find(|action| action.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// The conversation that issued the call (see
    /// `ToolCtx::conversation_generation`).
    pub generation: u64,
    pub action: Action,
    /// The new checklist; only filled for [`Action::Create`].
    pub state: State,
    pub id: String,
    pub detail: String,
}

/// The `workflow` tool. Events are dropped, never queued, when the consumer is
/// slow or gone: the checklist is a display aid and must not stall the agent.
#[derive(Debug, Clone, Default)]
pub struct WorkflowTool {
    pub events: Option<mpsc::Sender<Event>>,
}

impl Tool for WorkflowTool {
    fn name(&self) -> String {
        "workflow".to_string()
    }

    fn spec(&self) -> ToolSpec {
        let schema = json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "start", "complete", "fail", "skip", "clear"],
                },
                "title": {"type": "string"},
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string"},
                            "text": {"type": "string"},
                        },
                        "required": ["id", "text"],
                    },
                },
                "id": {"type": "string"},
                "detail": {"type": "string"},
            },
            "required": ["action"],
        });
        ToolSpec {
            name: "workflow".to_string(),
            description: "Create or update the visible workflow checklist. Use for multi-step tasks; Neo attaches tool and subagent activity automatically.".to_string(),
            input_schema: match schema {
                Value::Object(map) => map,
                _ => Input::new(),
            },
        }
    }

    fn run<'a>(
        &'a self,
        tcx: &'a ToolCtx,
        input: Input,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let event = parse_event(tcx.conversation_generation, &input)?;
            let action = event.action;
            if let Some(events) = &self.events {
                // Full or closed: drop the update rather than block the agent.
                let _ = events.try_send(event);
            }
            Ok(json!({"ok": true, "action": action.as_str()}).to_string())
        })
    }
}

fn parse_event(generation: u64, input: &Input) -> Result<Event, ToolError> {
    let name = string_value(input.get("action"));
    if name.is_empty() {
        return Err(ToolError::new("workflow: missing action"));
    }
    let Some(action) = Action::parse(&name) else {
        return Err(ToolError::new(format!(
            "workflow: unknown action {}",
            neo_support::gofmt::quote(&name)
        )));
    };
    let mut event = Event {
        generation,
        action,
        state: State::default(),
        id: string_value(input.get("id")),
        detail: string_value(input.get("detail")),
    };
    match action {
        Action::Create => {
            event.state.title = string_value(input.get("title"));
            event.state.items = parse_items(input.get("items"))?;
            if event.state.items.is_empty() {
                return Err(ToolError::new("workflow create: provide at least one item"));
            }
        }
        Action::Clear => {}
        Action::Start | Action::Complete | Action::Fail | Action::Skip => {
            if event.id.is_empty() {
                return Err(ToolError::new(format!(
                    "workflow {}: missing id",
                    action.as_str()
                )));
            }
        }
    }
    Ok(event)
}

fn parse_items(value: Option<&Value>) -> Result<Vec<Item>, ToolError> {
    let Some(Value::Array(raw)) = value else {
        return Err(ToolError::new("workflow create: items must be an array"));
    };
    let mut items = Vec::with_capacity(raw.len());
    for (index, value) in raw.iter().enumerate() {
        let number = index + 1;
        let Value::Object(map) = value else {
            return Err(ToolError::new(format!(
                "workflow create: item {number} must be an object"
            )));
        };
        let id = string_value(map.get("id"));
        let text = string_value(map.get("text"));
        if id.is_empty() || text.is_empty() {
            return Err(ToolError::new(format!(
                "workflow create: item {number} needs id and text"
            )));
        }
        items.push(Item {
            id,
            text,
            status: Status::Pending,
            detail: String::new(),
        });
    }
    Ok(items)
}

/// A trimmed string argument; anything that is not a string reads as empty.
fn string_value(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::input;
    use neo_base::Ctx;

    fn tool() -> (WorkflowTool, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel(1);
        (WorkflowTool { events: Some(tx) }, rx)
    }

    fn tcx(generation: u64) -> ToolCtx {
        let mut tcx = ToolCtx::new(Ctx::background());
        tcx.conversation_generation = generation;
        tcx
    }

    // Go: TestToolCreateEmitsWorkflow
    #[tokio::test]
    async fn create_emits_workflow() {
        let (tool, mut events) = tool();
        let out = tool
            .run(
                &tcx(7),
                input(json!({
                    "action": "create",
                    "title": "Release",
                    "items": [
                        {"id": "1", "text": "Review code"},
                        {"id": "2", "text": " Run tests "},
                    ],
                })),
            )
            .await
            .unwrap();
        assert_eq!(out, r#"{"action":"create","ok":true}"#);
        let event = events.try_recv().unwrap();
        assert_eq!(event.generation, 7);
        assert_eq!(event.action, Action::Create);
        assert_eq!(event.state.title, "Release");
        assert_eq!(event.state.items.len(), 2);
        assert_eq!(event.state.items[0].status, Status::Pending);
        assert_eq!(event.state.items[1].text, "Run tests");
    }

    // Go: TestToolRequiresIDForStatusActions
    #[tokio::test]
    async fn requires_id_for_status_actions() {
        let (tool, mut events) = tool();
        let err = tool
            .run(&tcx(0), input(json!({"action": "start"})))
            .await
            .unwrap_err();
        assert_eq!(err.message, "workflow start: missing id");
        assert!(events.try_recv().is_err());
        let out = tool
            .run(
                &tcx(0),
                input(json!({"action": "complete", "id": " 2 ", "detail": "ok"})),
            )
            .await
            .unwrap();
        assert_eq!(out, r#"{"action":"complete","ok":true}"#);
        let event = events.try_recv().unwrap();
        assert_eq!((event.id.as_str(), event.detail.as_str()), ("2", "ok"));
    }

    // Go: TestToolRejectsUnknownActionWithoutEmittingEvent
    #[tokio::test]
    async fn rejects_unknown_action_without_emitting_event() {
        let (tool, mut events) = tool();
        let err = tool
            .run(&tcx(0), input(json!({"action": "archive", "id": "1"})))
            .await
            .unwrap_err();
        assert_eq!(err.message, "workflow: unknown action \"archive\"");
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn validation_messages_and_dropped_events() {
        let tool = WorkflowTool::default();
        let run = |value| {
            let tool = tool.clone();
            async move { tool.run(&tcx(0), input(value)).await }
        };
        assert_eq!(
            run(json!({})).await.unwrap_err().message,
            "workflow: missing action"
        );
        assert_eq!(
            run(json!({"action": "create"})).await.unwrap_err().message,
            "workflow create: items must be an array"
        );
        assert_eq!(
            run(json!({"action": "create", "items": []}))
                .await
                .unwrap_err()
                .message,
            "workflow create: provide at least one item"
        );
        assert_eq!(
            run(json!({"action": "create", "items": ["x"]}))
                .await
                .unwrap_err()
                .message,
            "workflow create: item 1 must be an object"
        );
        assert_eq!(
            run(json!({"action": "create", "items": [{"id": "1", "text": "a"}, {"id": "2"}]}))
                .await
                .unwrap_err()
                .message,
            "workflow create: item 2 needs id and text"
        );
        // No consumer: the call still succeeds.
        assert_eq!(
            run(json!({"action": "clear"})).await.unwrap(),
            r#"{"action":"clear","ok":true}"#
        );
        // A full queue drops the update instead of blocking.
        let (full, _rx) = super::tests::tool();
        for _ in 0..3 {
            full.run(&tcx(0), input(json!({"action": "clear"})))
                .await
                .unwrap();
        }
    }

    #[test]
    fn spec_is_stable() {
        let spec = WorkflowTool::default().spec();
        assert_eq!(spec.name, "workflow");
        assert_eq!(spec.input_schema["required"], json!(["action"]));
        assert_eq!(
            spec.input_schema["properties"]["action"]["enum"],
            json!(["create", "start", "complete", "fail", "skip", "clear"])
        );
    }
}
