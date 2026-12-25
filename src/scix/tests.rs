use super::*;

#[test]
fn attachment_names_only_the_credential_variable() {
    let spec = scix("/opt/bin/fridica-agent-scix");
    assert!(spec.valid());
    assert!(!spec.auto_approve);
    assert_eq!(spec.env_vars, vec!["ADS_TOKEN"]);
    assert!(spec.args.is_empty());
}
