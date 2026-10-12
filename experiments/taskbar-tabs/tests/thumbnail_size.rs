use anyremote_taskbar_tabs_probe::bitmap::legacy_iconic_thumbnail_size;

#[test]
fn oversized_shell_request_respects_current_dwm_work_area_limit() -> anyhow::Result<()> {
    assert_eq!(
        legacy_iconic_thumbnail_size([400, 220], [400, 220], 96, [1920, 1056])?,
        [200, 110]
    );
    assert_eq!(
        legacy_iconic_thumbnail_size([400, 215], [400, 215], 96, [1920, 1032])?,
        [200, 107]
    );
    assert_eq!(
        legacy_iconic_thumbnail_size([400, 215], [400, 215], 192, [1920, 1032])?,
        [400, 215]
    );
    Ok(())
}

#[test]
fn portrait_work_area_and_smaller_shell_request_both_constrain_images() -> anyhow::Result<()> {
    assert_eq!(
        legacy_iconic_thumbnail_size([400, 400], [400, 400], 96, [1080, 1920])?,
        [113, 113]
    );
    assert_eq!(
        legacy_iconic_thumbnail_size([400, 200], [120, 80], 192, [1920, 1080])?,
        [120, 60]
    );
    assert_eq!(
        legacy_iconic_thumbnail_size([50, 25], [400, 400], 192, [1920, 1080])?,
        [50, 25]
    );
    Ok(())
}

#[test]
fn fractional_dpi_and_integer_rounding_preserve_each_hard_bound() -> anyhow::Result<()> {
    assert_eq!(
        legacy_iconic_thumbnail_size([1000, 1000], [1000, 1000], 120, [1920, 1080])?,
        [141, 141]
    );
    assert_eq!(
        legacy_iconic_thumbnail_size([400, 220], [400, 100], 96, [1920, 1056])?,
        [181, 100]
    );
    assert_eq!(
        legacy_iconic_thumbnail_size([1024, 1], [1, 1], 96, [1920, 1080])?,
        [1, 1]
    );
    Ok(())
}

#[test]
fn missing_request_or_work_area_is_not_silently_guessed() {
    assert!(legacy_iconic_thumbnail_size([400, 200], [0, 200], 96, [1920, 1080]).is_err());
    assert!(legacy_iconic_thumbnail_size([400, 200], [400, 200], 96, [1920, 0]).is_err());
    assert!(legacy_iconic_thumbnail_size([400, 200], [400, 200], 0, [1920, 1080]).is_err());
}
