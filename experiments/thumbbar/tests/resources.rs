use anyremote_thumbbar_probe::images::*;
use windows::Win32::System::Threading::*;

#[test]
fn repeated_snapshots_release_native_icons_bitmaps_and_image_lists() -> anyhow::Result<()> {
    fn cycle() -> anyhow::Result<()> {
        unsafe {
            let list = colored_list(50)?;
            let pixels = copy_list(list.0)?;
            assert_eq!(pixels.len(), 3);
        }
        Ok(())
    }
    cycle()?; // Initialize common-controls/GDI caches before measuring.
    unsafe {
        let process = GetCurrentProcess();
        let before = (
            GetGuiResources(process, GR_GDIOBJECTS),
            GetGuiResources(process, GR_USEROBJECTS),
        );
        for _ in 0..128 {
            cycle()?;
        }
        let after = (
            GetGuiResources(process, GR_GDIOBJECTS),
            GetGuiResources(process, GR_USEROBJECTS),
        );
        assert_eq!(before, after, "native resource count grew across copies");
    }
    Ok(())
}
