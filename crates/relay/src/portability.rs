//! Whether a request body can move between accounts: a reference to account-scoped state binds it to the
//! account that holds that state.

use phoebis_routing::Portability;
use phoebis_store::{BindCause, BindCauseKind};
use serde_json::Value;

use crate::identity::is_filed_word;

/// The class of the parsed body's references to account state, with what decided it: the hold class for a top-level
/// `container`, else the strongest class that a block of `messages` gives, decided by the first block in the walk's
/// order that gives it. The cause is `None` for the portable class, and its block type is `other` for a type that is
/// no filed word (`is_filed_word`). The relay's `BodyFacts::portability` and `BodyFacts::bind_cause` read it off the
/// parse it already ran.
pub fn portable_of(root: &Value) -> (Portability, Option<BindCause>) {
    let Some(object) = root.as_object() else {
        return (Portability::Portable, None);
    };
    if object.contains_key("container") {
        let cause = BindCause {
            kind: BindCauseKind::Container,
            block_type: None,
            message_index: None,
        };
        return (Portability::Hold, Some(cause));
    }
    let blocks = object
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .zip(0u32..)
        .filter_map(|(message, index)| Some((index, message.get("content")?.as_array()?)))
        .flat_map(|(index, blocks)| blocks.iter().map(move |block| (index, block)));
    let (class, decider) = strongest((Portability::Portable, None), blocks);
    // The client writes the type, and the bind keeps it in the store for the pin's life and answers it on three routes.
    let cause = decider.map(|decider| BindCause {
        kind: decider.kind,
        block_type: decider.block_type.map(|block_type| {
            if is_filed_word(block_type) {
                block_type
            } else {
                "other"
            }
            .into()
        }),
        message_index: Some(decider.message_index),
    });
    (class, cause)
}

/// The block that gave a class, borrowed from the body, so the walk builds a `BindCause` for the deciding block alone.
#[derive(Clone, Copy)]
struct Decider<'a> {
    kind: BindCauseKind,
    block_type: Option<&'a str>,
    message_index: u32,
}

/// A class with the block that gave it, `None` for the portable class.
type Reading<'a> = (Portability, Option<Decider<'a>>);

/// The strongest of `reading` and the classes that `blocks` give, each block beside the index of the message that
/// holds it. A block takes the cause over only with a strictly stronger class, so the first block of the strongest
/// class decides. `Hold` tops the order, so the walk stops at the first block that gives it.
fn strongest<'a>(
    mut reading: Reading<'a>,
    blocks: impl Iterator<Item = (u32, &'a Value)>,
) -> Reading<'a> {
    for (message_index, block) in blocks {
        let read = block_class(message_index, block);
        if read.0 > reading.0 {
            reading = read;
        }
        if reading.0 == Portability::Hold {
            break;
        }
    }
    reading
}

/// The class a block gives the request, with the blocks below it: the release class for a `web_search_tool_result` or
/// an `advisor_tool_result`, the hold class for another type that ends in `_tool_result` (a `web_fetch_tool_result`
/// aside) or for a `file_id` on the block itself or in its `source`, and the portable class otherwise. The walk then
/// reads the blocks of the block's own `content` array and of a `source` whose own `content` is an array, which is a
/// document's content source: the positions the Messages API places blocks at, and nothing else, so no `input` of a
/// tool call, no tool definition, no string and no `content` that is an object. The strongest class stands, so a web
/// search or an advisor result beside a hold reference never lowers it.
///
/// The cause names the block and the test that gave its class, the type's kind where the type and a `file_id` both
/// give the hold class. A block below decides where it gives a stronger class than the block above it, as an image
/// that names a file does inside a client tool's result.
fn block_class<'a>(message_index: u32, block: &'a Value) -> Reading<'a> {
    let block_type = block.get("type").and_then(Value::as_str);
    let by_type = match block_type {
        // A second account can refuse an advisor result, and Claude Code (2.1.332 to 2.1.336 measured) answers that
        // refusal by dropping each advisor call and each advisor result and sending the request once more. So a move
        // costs one refused request, where a hold leaves the conversation waiting for an account that cannot serve.
        // The cause has no word of its own for it, and a reader tells it from a web search by the block type.
        Some("advisor_tool_result") => (Portability::Release, Some(BindCauseKind::ToolResult)),
        Some("web_search_tool_result") => (Portability::Release, Some(BindCauseKind::WebSearch)),
        // A web fetch result holds no encrypted member, and a second account took one as it was sent.
        Some("web_fetch_tool_result") => (Portability::Portable, None),
        Some(kind) if kind.ends_with("_tool_result") => {
            (Portability::Hold, Some(BindCauseKind::ToolResult))
        }
        _ => (Portability::Portable, None),
    };
    let source = block.get("source");
    let names_file =
        block.get("file_id").is_some() || source.and_then(|source| source.get("file_id")).is_some();
    let (class, kind) = if names_file && by_type.0 != Portability::Hold {
        (Portability::Hold, Some(BindCauseKind::File))
    } else {
        by_type
    };
    let own = (
        class,
        kind.map(|kind| Decider {
            kind,
            block_type,
            message_index,
        }),
    );
    if class == Portability::Hold {
        return own;
    }
    let own_blocks = block.get("content").and_then(Value::as_array);
    let source_blocks = source
        .and_then(|source| source.get("content"))
        .and_then(Value::as_array);
    let below = own_blocks.into_iter().chain(source_blocks).flatten();
    strongest(own, below.map(|block| (message_index, block)))
}

#[cfg(test)]
mod tests {
    use super::{portable_of, BindCause, BindCauseKind, Portability};

    /// The body as the relay's facts read it: through the lenient parse, a body no reader parses read as portable.
    fn read(body: &[u8]) -> (Portability, Option<BindCause>) {
        phoebis_guardrails::parse_body(body)
            .map_or((Portability::Portable, None), |root| portable_of(&root))
    }

    fn class_of(body: &[u8]) -> Portability {
        read(body).0
    }

    fn block_cause(kind: BindCauseKind, block_type: &str, message_index: u32) -> Option<BindCause> {
        Some(BindCause {
            kind,
            block_type: Some(block_type.to_string()),
            message_index: Some(message_index),
        })
    }

    #[test]
    fn account_scoped_references_make_a_request_non_portable() {
        assert_eq!(
            class_of(br#"{"model":"m","container":"cont_1","messages":[]}"#),
            Portability::Hold
        );
        let document = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_1"}}]}]}"#;
        assert_eq!(class_of(document), Portability::Hold);
        let server_tool = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"code_execution_tool_result","tool_use_id":"x","content":{}}]}]}"#;
        assert_eq!(class_of(server_tool), Portability::Hold);
        let client_tool = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"x","content":"ok"}]}]}"#;
        assert_eq!(
            class_of(client_tool),
            Portability::Portable,
            "a client tool result is portable"
        );
        let text =
            br#"{"model":"m","messages":[{"role":"user","content":"the word file_id in text"}]}"#;
        assert_eq!(
            class_of(text),
            Portability::Portable,
            "a string mentioning the key is not a reference"
        );
    }

    #[test]
    fn a_body_cut_mid_pair_is_read_for_its_references() {
        // A lone surrogate escape, which the client sends for a string cut mid-pair: a strict decoder refuses the
        // body, and the container it names binds it all the same.
        let cut = br#"{"model":"m","container":"cont_1","messages":[{"role":"user","content":"cut \ud83d"}]}"#;
        assert!(serde_json::from_slice::<serde_json::Value>(cut).is_err());
        assert_eq!(class_of(cut), Portability::Hold);
        assert_eq!(
            class_of(br#"{"model":"m","messages":[{"role":"user","content":"cut \ud83d"}]}"#),
            Portability::Portable
        );
    }

    #[test]
    fn a_tool_calls_input_binds_no_request() {
        let container = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"batch","input":{"container":{"kind":"project","id":"p"}}}]}]}"#;
        assert_eq!(class_of(container), Portability::Portable);
        let file = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"batch","input":{"file_id":"file_1"}}]}]}"#;
        assert_eq!(class_of(file), Portability::Portable);
    }

    #[test]
    fn a_file_inside_a_tool_results_content_binds_the_request() {
        let body = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"image","source":{"type":"file","file_id":"file_1"}}]}]}]}"#;
        assert_eq!(class_of(body), Portability::Hold);
    }

    #[test]
    fn a_container_upload_binds_the_request() {
        let body = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"container_upload","file_id":"file_1"}]}]}"#;
        assert_eq!(class_of(body), Portability::Hold);
    }

    #[test]
    fn a_file_inside_a_documents_content_source_binds_the_request() {
        let body = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"document","source":{"type":"content","content":[{"type":"image","source":{"type":"file","file_id":"file_1"}}]}}]}]}"#;
        assert_eq!(class_of(body), Portability::Hold);
    }

    #[test]
    fn a_web_search_result_alone_gives_the_release_class_and_a_file_beside_it_the_hold_class() {
        let alone = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://example.com","title":"t","encrypted_content":"e"}]}]}]}"#;
        assert_eq!(class_of(alone), Portability::Release);
        let file_behind = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://example.com","title":"t","encrypted_content":"e"}]}]},{"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_1"}}]}]}"#;
        assert_eq!(class_of(file_behind), Portability::Hold);
        let file_ahead = br#"{"model":"m","messages":[{"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_1"}}]},{"role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://example.com","title":"t","encrypted_content":"e"}]}]}]}"#;
        assert_eq!(class_of(file_ahead), Portability::Hold);
    }

    #[test]
    fn an_advisor_result_alone_gives_the_release_class() {
        let body = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"advisor_tool_result","tool_use_id":"srvtoolu_1","content":{"type":"advisor_redacted_result","encrypted_content":"e"}}]}]}"#;
        assert_eq!(class_of(body), Portability::Release);
    }

    #[test]
    fn a_web_fetch_result_binds_no_request() {
        let body = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"web_fetch_tool_result","tool_use_id":"srvtoolu_1","content":{"type":"web_fetch_result","url":"https://example.com","content":{"type":"document","source":{"type":"text","media_type":"text/plain","data":"hi"}}}}]}]}"#;
        assert_eq!(class_of(body), Portability::Portable);
    }

    #[test]
    fn the_cause_is_the_first_block_of_the_strongest_class() {
        // Two blocks of each class that binds, so a walk that keeps the first cause it met names the web search result,
        // and a walk that takes the last block of a class names the advisor result or the container upload.
        let hold = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[]}]},{"role":"assistant","content":[{"type":"advisor_tool_result","tool_use_id":"srvtoolu_2","content":{"type":"advisor_redacted_result","encrypted_content":"e"}}]},{"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_1"}}]},{"role":"user","content":[{"type":"container_upload","file_id":"file_2"}]}]}"#;
        assert_eq!(
            read(hold),
            (
                Portability::Hold,
                block_cause(BindCauseKind::File, "document", 2)
            )
        );
        let release = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[]}]},{"role":"assistant","content":[{"type":"advisor_tool_result","tool_use_id":"srvtoolu_2","content":{"type":"advisor_redacted_result","encrypted_content":"e"}}]}]}"#;
        assert_eq!(
            read(release),
            (
                Portability::Release,
                block_cause(BindCauseKind::WebSearch, "web_search_tool_result", 0)
            )
        );
    }

    #[test]
    fn a_nested_block_that_names_a_file_is_the_cause() {
        let body = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"read","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"image","source":{"type":"file","file_id":"file_1"}}]}]}]}"#;
        assert_eq!(
            read(body),
            (
                Portability::Hold,
                block_cause(BindCauseKind::File, "image", 1)
            )
        );
    }

    #[test]
    fn a_block_type_past_the_filed_words_bound_reads_other() {
        let file_block = |block_type: &str| {
            format!(
                r#"{{"model":"m","messages":[{{"role":"user","content":[{{"type":"{block_type}","file_id":"file_1"}}]}}]}}"#
            )
        };
        let at_the_bound = "t".repeat(64);
        assert_eq!(
            read(file_block(&at_the_bound).as_bytes()),
            (
                Portability::Hold,
                block_cause(BindCauseKind::File, &at_the_bound, 0)
            )
        );
        assert_eq!(
            read(file_block(&"t".repeat(65)).as_bytes()),
            (
                Portability::Hold,
                block_cause(BindCauseKind::File, "other", 0)
            )
        );
    }

    #[test]
    fn an_advisor_result_gives_the_tool_result_cause() {
        let body = br#"{"model":"m","messages":[{"role":"assistant","content":[{"type":"advisor_tool_result","tool_use_id":"srvtoolu_1","content":{"type":"advisor_redacted_result","encrypted_content":"e"}}]}]}"#;
        assert_eq!(
            read(body),
            (
                Portability::Release,
                block_cause(BindCauseKind::ToolResult, "advisor_tool_result", 0)
            )
        );
    }
}
