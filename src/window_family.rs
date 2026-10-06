//! Explicit owner chains also cover owned WS_OVERLAPPED windows. GA_ROOTOWNER
//! follows GetParent semantics, which can stop at an owned overlapped window.
use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};
pub fn owned_by(window: HWND, root: HWND) -> bool {
    if root.0.is_null() {
        return false;
    }
    let top = unsafe { GetAncestor(window, GA_ROOT) };
    follows(top.0 as usize, root.0 as usize, |id| unsafe {
        GetWindow(HWND(id as *mut _), GW_OWNER)
            .unwrap_or_default()
            .0 as usize
    })
}
fn follows(mut window: usize, root: usize, mut owner: impl FnMut(usize) -> usize) -> bool {
    let mut seen = [0usize; 64];
    for index in 0..seen.len() {
        if window == 0 {
            return false;
        }
        if window == root {
            return true;
        }
        if seen[..index].contains(&window) {
            return false;
        }
        seen[index] = window;
        window = owner(window);
    }
    false
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_owner_chain_rejects_unrelated_and_cycles() {
        let owner = |id| match id {
            3 => 2,
            2 => 1,
            8 => 9,
            9 => 8,
            _ => 0,
        };
        assert!(follows(3, 1, owner));
        assert!(follows(1, 1, owner));
        assert!(!follows(3, 4, owner));
        assert!(!follows(8, 1, owner));
        assert!(!follows(0, 1, owner));
    }
}
