use super::*;

fn disabled() -> Node {
    Node {
        values: Vec::new(),
        children: vec![(
            "LanguageProfile".into(),
            Node {
                values: Vec::new(),
                children: [0x0404, 0x0409, 0x0411, 0x0412, 0x0804]
                    .into_iter()
                    .map(|language| {
                        (
                            format!("0x{language:08x}"),
                            Node {
                                values: Vec::new(),
                                children: vec![(
                                    format!("{{{PROFILE:?}}}"),
                                    Node {
                                        values: vec![Value {
                                            name: "Enable".into(),
                                            kind: REG_DWORD.0,
                                            data: vec![0; 4],
                                        }],
                                        children: Vec::new(),
                                    },
                                )],
                            },
                        )
                    })
                    .collect(),
            },
        )],
    }
}

fn leaf(tree: &mut Node) -> &mut Node {
    &mut tree.children[0].1.children[0].1.children[0].1
}

#[test]
fn retained_disabled_preferences_and_empty_containers_are_not_registration() {
    assert!(validate(&disabled(), 0).is_ok());
    assert!(validate(&Node::default(), 0).is_ok());
    let mut value = disabled();
    value.children[0].1.children[0].1.children.clear();
    assert!(validate(&value, 0).is_ok());
}

#[test]
fn active_or_ambiguous_profile_preferences_are_rejected() {
    for data in [vec![1, 0, 0, 0], vec![0; 2], vec![]] {
        let mut tree = disabled();
        leaf(&mut tree).values[0].data = data;
        assert!(validate(&tree, 0).is_err());
    }
    let mut tree = disabled();
    leaf(&mut tree).values[0].kind = 1; // REG_SZ, even if its bytes look like zero.
    assert!(validate(&tree, 0).is_err());
    let mut tree = disabled();
    leaf(&mut tree).values[0].name = "Unknown".into();
    assert!(validate(&tree, 0).is_err());
    let mut tree = disabled();
    leaf(&mut tree).values.clear();
    assert!(validate(&tree, 0).is_err());
}

#[test]
fn registration_or_foreign_profile_cannot_hide_in_disabled_preferences() {
    let mut tree = disabled();
    tree.values.push(Value {
        name: String::new(),
        kind: 1,
        data: vec![0; 2],
    });
    assert!(validate(&tree, 0).is_err());
    let mut tree = disabled();
    tree.children[0].1.children[0].1.children[0].0 = format!("{{{:?}}}", super::super::CLSID);
    assert!(validate(&tree, 0).is_err());
    let mut tree = disabled();
    leaf(&mut tree)
        .children
        .push(("Nested".into(), Node::default()));
    assert!(validate(&tree, 0).is_err());
    for name in ["0x00000000", "0x00010000", "0x0409", "注册数据无效"] {
        let mut tree = disabled();
        tree.children[0].1.children[0].0 = name.into();
        assert!(validate(&tree, 0).is_err());
    }
}
