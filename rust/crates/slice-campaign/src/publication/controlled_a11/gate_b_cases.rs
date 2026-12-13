//! Recompute typed comparisons from the frozen case oracle. Attribution is
//! established separately by the keeper's private terminal stream and the
//! checked closure for exactly the linked evaluator and candidate.

use crate::{CampaignError, Result, codec::raw_sha256, require_sha};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

const ORACLE: &str = "a11_case_oracle_v1 ";
const OBSERVATION: &str = "a11_case_observation_v1 ";
const MAX_CAPTURE: usize = 8 * 1024 * 1024;
const MAX_ROW: usize = 16 * 1024;

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Row {
    input: Input,
    observation: Observation,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Input {
    case: String,
    source_commit: String,
    register_tree: String,
    manifest: Pin,
    request_sha256: String,
    registered_decision_id: String,
    registered_decision_revision: String,
    decision_register_source: Pin,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Pin {
    commit: String,
    path: String,
    blob: String,
    sha256: String,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Observation {
    Comparison {
        relation: Relation,
        request_sha256: String,
        decision_id: String,
        decision_revision: String,
        decision_source: Pin,
    },
    Refusal {
        error: Refusal,
        reason: String,
    },
    UnexpectedAcceptance,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Relation {
    ExactMatch,
    Different,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Refusal {
    Unsupported,
    Invalid,
}

fn invalid(reason: &str) -> CampaignError {
    CampaignError::Subject(format!("Gate B cases: {reason}"))
}

fn rows(raw: &[u8], prefix: &str, foreign: &str, expected_ids: &[String]) -> Result<Vec<Row>> {
    if raw.len() > MAX_CAPTURE || !raw.ends_with(b"\n") || expected_ids.is_empty() {
        return Err(invalid("missing, partial or oversized capture"));
    }
    let unique: BTreeSet<_> = expected_ids.iter().collect();
    if unique.len() != expected_ids.len() || expected_ids.iter().any(|id| id.trim().is_empty()) {
        return Err(invalid("pinned case list has duplicate or empty IDs"));
    }
    let mut rows = Vec::new();
    for line in std::str::from_utf8(raw)
        .map_err(|_| invalid("capture is not UTF-8"))?
        .split_terminator('\n')
    {
        if line.starts_with(foreign) {
            return Err(invalid("oracle and feature output crossed"));
        }
        let Some(body) = line.strip_prefix(prefix) else {
            // Cargo/libtest logs are not case evidence.
            continue;
        };
        if body.len() > MAX_ROW || rows.len() == expected_ids.len() {
            return Err(invalid("extra or oversized case row"));
        }
        let row: Row = serde_json::from_str(body).map_err(|_| invalid("malformed case row"))?;
        if row.input.case != expected_ids[rows.len()] {
            return Err(invalid("missing, duplicate, extra or reordered case"));
        }
        rows.push(row);
    }
    if rows.len() != expected_ids.len() {
        return Err(invalid("incomplete case readback"));
    }
    Ok(rows)
}

pub struct CheckedGateBCase {
    pub(crate) input_id: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) passed: bool,
}

impl CheckedGateBCase {
    pub fn input_id(&self) -> &str {
        &self.input_id
    }
    /// Canonical bytes for the independently owned `gate-b-case-{i}` member.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn passed(&self) -> bool {
        self.passed
    }
}

/// Reconstructs the byte comparison, not the attribution needed at issuance.
/// Even a complete success here can come from an unrelated source.
#[cfg(test)]
pub(super) fn replay_unattributed_case_outputs(
    expected_ids: &[String],
    oracle: &[u8],
    oracle_sha256: &str,
    feature_stdout: &[u8],
    execution_sha256: &str,
) -> Result<Vec<CheckedGateBCase>> {
    let actual = rows(feature_stdout, OBSERVATION, ORACLE, expected_ids)?;
    compare(expected_ids, oracle, oracle_sha256, actual, execution_sha256)
}

/// The separate terminal channel has no logging grammar. Every line must be
/// one complete typed record, exactly once in the pinned order. Stdout is
/// deliberately not an input to this function.
pub(super) fn check_terminal_cases(
    expected_ids: &[String],
    oracle: &[u8],
    oracle_sha256: &str,
    terminal: &[u8],
    execution_sha256: &str,
) -> Result<Vec<CheckedGateBCase>> {
    let actual = rows(terminal, "", ORACLE, expected_ids)?;
    compare(expected_ids, oracle, oracle_sha256, actual, execution_sha256)
}

fn compare(
    expected_ids: &[String],
    oracle: &[u8],
    oracle_sha256: &str,
    actual: Vec<Row>,
    execution_sha256: &str,
) -> Result<Vec<CheckedGateBCase>> {
    require_sha(execution_sha256, "Gate B execution")?;
    if raw_sha256(oracle) != oracle_sha256 {
        return Err(invalid("case oracle differs from frozen cases pin"));
    }
    let expected = rows(oracle, ORACLE, OBSERVATION, expected_ids)?;
    expected
        .into_iter()
        .zip(actual)
        .map(|(expected, actual)| {
            if expected.input != actual.input {
                return Err(invalid("observed fixture differs from exact frozen input"));
            }
            if expected.observation == Observation::UnexpectedAcceptance {
                return Err(invalid("frozen oracle cannot expect unexpected acceptance"));
            }
            let passed = expected.observation == actual.observation;
            let body: Value = serde_json::json!({
                "schema":"work-engine.controlled-a11.gate-b-case.v1",
                "executionSha256":execution_sha256,
                "casesSha256":oracle_sha256,
                "input":expected.input,
                "expected":expected.observation,
                "observed":actual.observation,
                "passed":passed,
            });
            Ok(CheckedGateBCase {
                input_id: expected.input.case,
                bytes: serde_json::to_vec(&body).map_err(|_| invalid("cannot retain case"))?,
                passed,
            })
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    pub(in super::super) fn row(id: &str) -> Value {
        let pin = json!({"commit":"a".repeat(40),"path":"inert.json","blob":"b".repeat(40),"sha256":"c".repeat(64)});
        json!({"input":{"case":id,"source_commit":"a".repeat(40),"register_tree":"d".repeat(40),
            "manifest":pin,"request_sha256":"e".repeat(64),"registered_decision_id":"owner",
            "registered_decision_revision":"v1","decision_register_source":pin},
            "observation":{"kind":"refusal","error":"unsupported","reason":"historical or different decision revision"}})
    }

    pub(in super::super) fn capture(ids: &[&str], oracle: bool) -> Vec<u8> {
        ids.iter()
            .map(|id| format!("{}{}\n", if oracle { ORACLE } else { OBSERVATION }, row(id)))
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn exact_rows_only_and_distinguish_different_outcome_from_unknown() {
        let ids = vec!["a".to_owned(), "b".to_owned()];
        let oracle = capture(&["a", "b"], true);
        let actual = capture(&["a", "b"], false);
        let oracle_sha = raw_sha256(&oracle);
        let execution_sha = "1".repeat(64);
        let check = |raw: &[u8]| {
            replay_unattributed_case_outputs(&ids, &oracle, &oracle_sha, raw, &execution_sha)
        };
        assert!(check(&actual).unwrap().iter().all(CheckedGateBCase::passed));
        let drift = String::from_utf8(actual.clone()).unwrap();
        let failed = check(
            drift
                .replace("historical or different decision revision", "other")
                .as_bytes(),
        )
        .unwrap();
        assert!(failed.iter().all(|row| !row.passed()));
        let unexpected = ids
            .iter()
            .map(|id| {
                let mut row = row(id);
                row["observation"] = json!({"kind":"unexpected_acceptance"});
                format!("{OBSERVATION}{row}\n")
            })
            .collect::<String>();
        assert!(
            check(unexpected.as_bytes())
                .unwrap()
                .iter()
                .all(|row| !row.passed())
        );
        assert!(check(drift.replace("inert.json", "crossed.json").as_bytes()).is_err());
        assert!(check(&capture(&["a", "a"], false)).is_err());
        assert!(check(&capture(&["b", "a"], false)).is_err());
        assert!(check(&capture(&["a", "b", "c"], false)).is_err());
        assert!(check(&actual[..actual.len() - 1]).is_err());
        assert!(check(&oracle).is_err());
        assert!(check(b"test result: ok. 1 passed\n").is_err());
        assert!(
            replay_unattributed_case_outputs(
                &ids,
                &oracle,
                &execution_sha,
                &actual,
                &execution_sha
            )
            .is_err()
        );
    }
}
