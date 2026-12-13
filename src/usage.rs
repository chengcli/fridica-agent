//! Per-request usage, excluding history inherited from resumed or forked sessions.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Disjoint token counts. Cache creation counts as fresh input. Reasoning is
/// already included in provider output and must not be added a second time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub cached: u64,
    pub output: u64,
}

impl Usage {
    pub fn total(self) -> u64 {
        self.input
            .saturating_add(self.cached)
            .saturating_add(self.output)
    }

    fn add(self, other: Self) -> Option<Self> {
        Some(Self {
            input: self.input.checked_add(other.input)?,
            cached: self.cached.checked_add(other.cached)?,
            output: self.output.checked_add(other.output)?,
        })
    }

    pub(crate) fn claude(v: &Value) -> Option<Self> {
        Some(Self {
            input: v["input_tokens"]
                .as_u64()?
                .checked_add(optional(v, "cache_creation_input_tokens")?)?,
            cached: optional(v, "cache_read_input_tokens")?,
            output: v["output_tokens"].as_u64()?,
        })
    }

    fn codex(v: &Value) -> Option<Self> {
        let cached = optional(v, "cachedInputTokens")?;
        Some(Self {
            input: v["inputTokens"].as_u64()?.checked_sub(cached)?,
            cached,
            output: v["outputTokens"].as_u64()?,
        })
    }
}

fn optional(v: &Value, key: &str) -> Option<u64> {
    v.get(key).map_or(Some(0), Value::as_u64)
}

#[derive(Default)]
pub(crate) struct Meter {
    pub current: Option<Usage>,
    previous: Option<Usage>,
    pub sum: Option<Usage>,
}

impl Meter {
    // First update can contain an entire prior thread. Count only the last
    // model call, then use changes in cumulative counters to ignore repeats.
    pub fn codex(&mut self, snapshot: &Value) {
        let Some(total) = Usage::codex(&snapshot["total"]) else {
            self.sum = None;
            return;
        };
        let next = match self.previous {
            None => Usage::codex(&snapshot["last"]),
            Some(prev) => self.current.and_then(|current| {
                current.add(Usage {
                    input: total.input.checked_sub(prev.input)?,
                    cached: total.cached.checked_sub(prev.cached)?,
                    output: total.output.checked_sub(prev.output)?,
                })
            }),
        };
        self.previous = Some(total);
        self.current = next;
    }

    pub fn begin(&mut self) {
        self.previous = None;
        self.current = None;
    }

    pub fn finish(&mut self) {
        self.sum = self.sum.and_then(|sum| sum.add(self.current?));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn resumed_snapshots_and_repair() {
        let mut m = Meter {
            sum: Some(Usage::default()),
            ..Default::default()
        };
        let update = |n| {
            json!({"total":{"inputTokens":n,"cachedInputTokens":500,"outputTokens":50},
            "last":{"inputTokens":100,"cachedInputTokens":30,"outputTokens":10,"reasoningOutputTokens":5}})
        };
        m.codex(&update(1000));
        m.codex(&update(1000));
        m.codex(&update(1050));
        m.finish();
        assert_eq!(
            m.sum.unwrap(),
            Usage {
                input: 120,
                cached: 30,
                output: 10
            }
        );
        m.begin();
        m.current = Usage::claude(
            &json!({"input_tokens":5,"cache_creation_input_tokens":2,"cache_read_input_tokens":3,"output_tokens":4}),
        );
        m.finish();
        assert_eq!(m.sum.unwrap().total(), 174);
        m.begin();
        m.finish();
        assert_eq!(m.sum, None);
    }
}
