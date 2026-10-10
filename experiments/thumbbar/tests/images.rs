use anyremote_thumbbar_probe::images::*;
use windows::Win32::{
    Foundation::TRUE,
    Graphics::Gdi::*,
    UI::{Controls::*, WindowsAndMessaging::*},
};

#[test]
fn icon_and_list_copies_survive_source_destruction_and_replacement() -> anyhow::Result<()> {
    unsafe {
        let source = colored_icon(110)?;
        let owned = OwnedIcon(CopyIcon(source.0)?);
        let pixels = copy_icon(source.0)?;
        drop(source);
        assert_eq!(pixels, copy_icon(owned.0)?);
        assert!(
            pixels
                .color
                .as_ref()
                .unwrap()
                .bgra
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] == 128)
        );

        let source = colored_list(40)?;
        let duplicate = OwnedList(ImageList_Duplicate(source.0));
        let pixels = copy_list(source.0)?;
        let other = colored_icon(230)?;
        assert_eq!(ImageList_ReplaceIcon(source.0, 0, other.0), 0);
        assert_ne!(pixels, copy_list(source.0)?);
        drop(source);
        assert_eq!(pixels, copy_list(duplicate.0)?);
    }
    Ok(())
}

#[test]
fn monochrome_and_xor_planes_survive_copy() -> anyhow::Result<()> {
    unsafe {
        let bits = [0xaa_u8; 256];
        let bitmap = CreateBitmap(32, 64, 1, 1, Some(bits.as_ptr().cast()));
        let source = CreateIconIndirect(&ICONINFO {
            fIcon: TRUE,
            hbmMask: bitmap,
            ..Default::default()
        });
        let _ = DeleteObject(bitmap.into());
        let source = OwnedIcon(source?);
        let pixels = copy_icon(source.0)?;
        drop(source);
        assert!(pixels.color.is_none());
        assert_eq!((pixels.mask.width, pixels.mask.height), (32, 64));
        assert_eq!(pixels.mask.bgra.len(), 32 * 64 * 4);
    }
    Ok(())
}
