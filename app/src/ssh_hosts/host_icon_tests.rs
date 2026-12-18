use super::*;

#[derive(Deserialize)]
struct Holder {
    #[serde(default, deserialize_with = "deserialize_lenient")]
    icon: Option<HostIcon>,
}

#[test]
fn every_icon_reads_back_from_its_stored_name() {
    for icon in enum_iterator::all::<HostIcon>() {
        let name = toml::Value::try_from(icon).unwrap();
        let name = name.as_str().unwrap();
        let holder: Holder = toml::from_str(&format!("icon = \"{name}\"")).unwrap();
        assert_eq!(holder.icon, Some(icon), "{name}");
    }
}

#[test]
fn unknown_or_missing_names_read_as_no_icon() {
    let holder: Holder = toml::from_str("icon = \"spaceship\"").unwrap();
    assert_eq!(holder.icon, None);
    let holder: Holder = toml::from_str("").unwrap();
    assert_eq!(holder.icon, None);
    assert!(HostIcon::deserialize(toml::Value::from("server")).is_ok());
}

/// Tabs store this JSON across restarts, so its shape must not drift.
#[test]
fn avatar_json_is_stable_and_round_trips() {
    let cases = [
        (HostAvatar::Icon(HostIcon::Ubuntu), r#"{"icon":"ubuntu"}"#),
        (
            HostAvatar::Image("C:/pics/web.png".to_string()),
            r#"{"image":"C:/pics/web.png"}"#,
        ),
    ];
    for (avatar, json) in cases {
        assert_eq!(serde_json::to_string(&avatar).unwrap(), json);
        assert_eq!(serde_json::from_str::<HostAvatar>(json).unwrap(), avatar);
    }
}
