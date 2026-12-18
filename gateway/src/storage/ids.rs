//! Single Gateway minting module for prefixed opaque UUIDv7 record IDs.
//!
//! Every `event_records` ID is 36 ASCII bytes: `<3-char prefix>_<32 hex chars>`
//! where the suffix is `Uuid::now_v7().simple()`. Receivers treat IDs as opaque
//! non-empty strings and must never parse prefixes.

use uuid::Uuid;

fn mint(prefix: &str) -> String {
    debug_assert_eq!(prefix.len(), 3);
    format!("{prefix}_{}", Uuid::now_v7().simple())
}

pub fn user_input_id() -> String {
    mint("inp")
}

pub fn generation_id() -> String {
    mint("gen")
}

pub fn tool_request_id() -> String {
    mint("req")
}

pub fn tool_result_id() -> String {
    mint("res")
}

pub fn task_id() -> String {
    mint("tsk")
}

pub fn reasoner_event_id() -> String {
    mint("rev")
}

pub fn silence_trigger_id() -> String {
    mint("sil")
}

pub fn compaction_summary_id() -> String {
    mint("cmp")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_ids_use_prefixed_hyphenless_uuid_v7() {
        let samples = [
            ("inp_", user_input_id()),
            ("gen_", generation_id()),
            ("req_", tool_request_id()),
            ("res_", tool_result_id()),
            ("tsk_", task_id()),
            ("rev_", reasoner_event_id()),
            ("sil_", silence_trigger_id()),
            ("cmp_", compaction_summary_id()),
        ];
        for (prefix, id) in &samples {
            assert!(id.starts_with(prefix), "{id} missing prefix {prefix}");
            assert_eq!(id.len(), 36, "{id} must be 36 ASCII bytes");
            let hex = &id[4..];
            assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            // UUIDv7 version nibble is at hex index 12.
            assert_eq!(hex.as_bytes()[12], b'7', "{id} must encode UUIDv7");
        }
        assert_ne!(generation_id(), generation_id());
    }
}
