//! Session references are host state. A change of appointment requires a new handle.
use crate::{Error, Failure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Manager,
    Worker,
    Reviewer,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Appointment {
    pub thread: String,
    pub member: String,
    pub role: Role,
    /// Host-issued generation; changes on every reappointment.
    pub generation: u64,
}

const PREFIX: &str = "fridica-role-v1:";

impl Appointment {
    pub(super) fn session(&self, id: &str) -> String {
        if id.is_empty() {
            return String::new();
        }
        format!("{PREFIX}{}", serde_json::json!([self, id]))
    }
}

pub(super) fn unwrap_session(expected: Option<&Appointment>, id: &str) -> Result<String, Error> {
    if id.is_empty() {
        return Ok(String::new());
    }
    let refused = || Error::new(Failure::Refusal, "session_appointment_mismatch", "");
    match (expected, id.strip_prefix(PREFIX)) {
        (None, None) => Ok(id.to_owned()),
        (Some(binding), Some(raw)) => {
            let (stored, session): (Appointment, String) =
                serde_json::from_str(raw).map_err(|_| refused())?;
            if binding != &stored || session.is_empty() {
                return Err(refused());
            }
            Ok(session)
        }
        _ => Err(refused()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_same_appointment_resumes_its_session() {
        let a = Appointment {
            thread: "thread".into(),
            member: "member".into(),
            role: Role::Worker,
            generation: 2,
        };
        let id = a.session("backend");
        assert_eq!(unwrap_session(Some(&a), &id).unwrap(), "backend");
        assert!(unwrap_session(None, &id).is_err());
        assert!(unwrap_session(Some(&a), "backend").is_err());
        assert!(unwrap_session(
            Some(&Appointment {
                generation: 3,
                ..a.clone()
            }),
            &id
        )
        .is_err());
        assert!(unwrap_session(
            Some(&Appointment {
                role: Role::Reviewer,
                ..a
            }),
            &id
        )
        .is_err());
    }
}
