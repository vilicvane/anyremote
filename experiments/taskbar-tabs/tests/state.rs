use anyremote_taskbar_tabs_probe::{
    bitmap::{copy, fixture_image},
    model::Snapshot,
};
use serde_json::json;

#[test]
fn membership_order_activation_and_failed_calls() -> anyhow::Result<()> {
    let mut s = Snapshot {
        complete: true,
        ..Default::default()
    };
    for id in [42, 9, 71] {
        s.observe(
            &json!({"kind":"register","tab":id,"parent":1,"title":format!("Tab {id}"),"hr":0}),
        )?;
    }
    s.observe(&json!({"kind":"order","tab":71,"before":42,"hr":0}))?;
    s.observe(&json!({"kind":"active","tab":9,"hr":0}))?;
    s.observe(&json!({"kind":"unregister","tab":9,"hr":-1}))?;
    assert_eq!(
        s.tabs.iter().map(|t| t.source).collect::<Vec<_>>(),
        [71, 42, 9]
    );
    assert_eq!(s.active, Some(9));
    s.observe(&json!({"kind":"unregister","tab":9,"hr":0}))?;
    assert_eq!(s.active, None);
    assert_eq!(s.tabs.len(), 2);
    Ok(())
}

#[test]
fn late_pixels_cannot_invent_membership_or_order() -> anyhow::Result<()> {
    let mut s = Snapshot::default();
    s.observe(&json!({"kind":"order","tab":71,"before":42,"hr":0}))?;
    s.observe(&json!({"kind":"active","tab":71,"hr":0}))?;
    s.observe(&json!({"kind":"thumbnail","tab":71,"image":fixture_image(0,0,20,10),"hr":0}))?;
    assert!(!s.complete);
    assert!(s.tabs.is_empty());
    assert_eq!(s.active, Some(71));
    Ok(())
}

#[test]
fn captured_bitmap_survives_original_delete() -> anyhow::Result<()> {
    let original = fixture_image(2, 7, 43, 29);
    let captured = {
        let bitmap = original.bitmap()?;
        unsafe { copy(bitmap.0)? }
    };
    assert_eq!(captured.pixels()?, original.pixels()?);
    let restored = captured.bitmap()?;
    assert_eq!(unsafe { copy(restored.0)? }.pixels()?, original.pixels()?);
    Ok(())
}

#[test]
fn successful_source_update_with_failed_copy_invalidates_old_pixels() -> anyhow::Result<()> {
    let mut snapshot = Snapshot::default();
    snapshot.observe(&json!({"kind":"register","tab":1,"parent":2,"hr":0}))?;
    snapshot
        .observe(&json!({"kind":"thumbnail","tab":1,"image":fixture_image(0,0,20,10),"hr":0}))?;
    assert!(snapshot.tabs[0].thumbnail.is_some());
    snapshot
        .observe(&json!({"kind":"thumbnail","tab":1,"image":null,"error":"copy failed","hr":0}))?;
    assert!(snapshot.tabs[0].thumbnail.is_none());
    Ok(())
}
