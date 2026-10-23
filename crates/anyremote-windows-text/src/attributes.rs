use crate::agent::Count;
use std::cell::Cell;
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, Variant::*},
        UI::TextServices::*,
    },
    core::{BSTR, GUID, implement},
};
pub const GUIDS: [GUID; 6] = [
    GUID::from_u128(0x677eaf02_1e48_4b75_9215_b6b971a30a00),
    GUID::from_u128(0x677eaf02_1e48_4b75_9215_b6b971a30a01),
    GUID::from_u128(0x677eaf02_1e48_4b75_9215_b6b971a30a02),
    GUID::from_u128(0x677eaf02_1e48_4b75_9215_b6b971a30a03),
    GUID::from_u128(0x677eaf02_1e48_4b75_9215_b6b971a30a04),
    GUID::from_u128(0x677eaf02_1e48_4b75_9215_b6b971a30a05),
];
#[implement(ITfDisplayAttributeInfo)]
struct Info {
    index: usize,
    _count: Count,
}
impl ITfDisplayAttributeInfo_Impl for Info_Impl {
    fn GetGUID(&self) -> windows::core::Result<GUID> {
        Ok(GUIDS[self.index])
    }
    fn GetDescription(&self) -> windows::core::Result<BSTR> {
        Ok(BSTR::from("AnyRemote composition"))
    }
    fn GetAttributeInfo(&self, p: *mut TF_DISPLAYATTRIBUTE) -> windows::core::Result<()> {
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        let targeted = matches!(self.index, 1 | 3);
        let d = TF_DISPLAYATTRIBUTE {
            lsStyle: if self.index == 0 {
                TF_LS_DOT
            } else {
                TF_LS_SOLID
            },
            fBoldLine: targeted.into(),
            bAttr: TF_DA_ATTR_INFO(self.index as i32),
            ..Default::default()
        };
        // SAFETY: COM supplies a writable attribute pointer, checked for null above.
        unsafe {
            p.write(d);
        }
        Ok(())
    }
    fn SetAttributeInfo(&self, _p: *const TF_DISPLAYATTRIBUTE) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Reset(&self) -> windows::core::Result<()> {
        Ok(())
    }
}
pub fn info(index: usize) -> ITfDisplayAttributeInfo {
    Info {
        index,
        _count: Count::new(),
    }
    .into()
}
#[implement(IEnumTfDisplayAttributeInfo)]
struct Enumeration {
    position: Cell<usize>,
    _count: Count,
}
impl IEnumTfDisplayAttributeInfo_Impl for Enumeration_Impl {
    fn Clone(&self) -> windows::core::Result<IEnumTfDisplayAttributeInfo> {
        Ok(Enumeration {
            position: Cell::new(self.position.get()),
            _count: Count::new(),
        }
        .into())
    }
    fn Next(
        &self,
        count: u32,
        out: *mut Option<ITfDisplayAttributeInfo>,
        fetched: *mut u32,
    ) -> windows::core::Result<()> {
        // SAFETY: COM supplies count output slots and an optional fetched pointer; null combinations are rejected.
        unsafe {
            if out.is_null() || (fetched.is_null() && count != 1) {
                return Err(E_POINTER.into());
            }
            if !fetched.is_null() {
                *fetched = 0;
            }
            let n = (GUIDS.len() - self.position.get()).min(count as usize);
            for i in 0..n {
                out.add(i).write(Some(info(self.position.get() + i)));
            }
            self.position.set(self.position.get() + n);
            if !fetched.is_null() {
                *fetched = n as u32;
            }
            if n < count as usize {
                Err(S_FALSE.into())
            } else {
                Ok(())
            }
        }
    }
    fn Reset(&self) -> windows::core::Result<()> {
        self.position.set(0);
        Ok(())
    }
    fn Skip(&self, count: u32) -> windows::core::Result<()> {
        let old = self.position.get();
        self.position.set((old + count as usize).min(GUIDS.len()));
        if count as usize > GUIDS.len() - old {
            Err(S_FALSE.into())
        } else {
            Ok(())
        }
    }
}
pub fn enumerate() -> IEnumTfDisplayAttributeInfo {
    Enumeration {
        position: Cell::new(0),
        _count: Count::new(),
    }
    .into()
}

/// # Safety
/// The caller owns a write edit cookie for the context and range.
pub unsafe fn apply(
    ctx: &ITfContext,
    range: &ITfRange,
    cookie: u32,
    attrs: &[u8],
) -> windows::core::Result<()> {
    // SAFETY: The caller owns the write cookie and validated attributes; cloned segments stay within the retained range.
    unsafe {
        let property = ctx.GetProperty(&GUID_PROP_ATTRIBUTE)?;
        property.Clear(cookie, range)?;
        let category: ITfCategoryMgr =
            CoCreateInstance(&CLSID_TF_CategoryMgr, None, CLSCTX_INPROC_SERVER)?;
        let mut start = 0;
        while start < attrs.len() {
            let attr = attrs[start] as usize;
            let mut end = start + 1;
            while end < attrs.len() && attrs[end] as usize == attr {
                end += 1;
            }
            let segment = range.Clone()?;
            segment.Collapse(cookie, TF_ANCHOR_START)?;
            let mut shifted = 0;
            segment.ShiftEnd(cookie, end as i32, &mut shifted, std::ptr::null())?;
            if shifted != end as i32 {
                return Err(E_INVALIDARG.into());
            }
            segment.ShiftStart(cookie, start as i32, &mut shifted, std::ptr::null())?;
            if shifted != start as i32 {
                return Err(E_INVALIDARG.into());
            }
            let atom = category.RegisterGUID(&GUIDS[attr])?;
            let value = VARIANT::from(atom as i32);
            property.SetValue(cookie, &segment, &value)?;
            start = end;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::Interface;
    #[test]
    fn com_enumerator_reports_partial_fetch_and_keeps_clone_position() {
        // SAFETY: The local COM implementation and output arrays are retained for each synchronous test call.
        unsafe {
            let items = enumerate();
            let mut first = [None, None];
            let mut fetched = 0;
            assert_eq!(
                (items.vtable().Next)(items.as_raw(), 2, first.as_mut_ptr().cast(), &mut fetched),
                S_OK
            );
            assert_eq!(fetched, 2);
            let first: [Option<ITfDisplayAttributeInfo>; 2] = first;
            assert_eq!(first[1].as_ref().unwrap().GetGUID().unwrap(), GUIDS[1]);
            let clone = items.Clone().unwrap();
            let mut rest: [Option<ITfDisplayAttributeInfo>; 6] = Default::default();
            assert_eq!(
                (clone.vtable().Next)(clone.as_raw(), 6, rest.as_mut_ptr().cast(), &mut fetched),
                S_FALSE
            );
            assert_eq!(fetched, 4);
            assert_eq!(rest[0].as_ref().unwrap().GetGUID().unwrap(), GUIDS[2]);
            let mut style = TF_DISPLAYATTRIBUTE::default();
            first[1]
                .as_ref()
                .unwrap()
                .GetAttributeInfo(&mut style)
                .unwrap();
            assert!(style.fBoldLine.as_bool());
            assert_eq!(style.bAttr.0, 1);
            items.Reset().unwrap();
            assert_eq!((items.vtable().Skip)(items.as_raw(), 7), S_FALSE);
        }
    }
}
