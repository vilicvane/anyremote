use super::super::test_observation::observe;
use super::*;
use crate::runtime::native_test_desktop;
use windows::{Win32::UI::Input::Ime::ImmDisableIME, core::w};

#[test]
fn native_members_reorder_at_overlap_and_stale_binding_prevents_all_writes() {
    native_test_desktop::run(|| {
        // SAFETY: own UI thread on its private, never-input desktop.
        unsafe { ImmDisableIME(GetCurrentThreadId()).unwrap() };
        let _pixels = crate::native::PhysicalPixels::new().unwrap();
        // SAFETY: create thread-owned STATIC windows on this private desktop.
        let handles = [20, 35, 650].map(|x| unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("layout fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                80,
                260,
                220,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let tracker = WindowTracker::new().unwrap();
        let targets = handles.map(|h| tracker.track(h).unwrap());
        let foreign = observe(|| Ok(targets[2].snapshot()?.window));
        let plan = |i: usize, x: i32| {
            let s = observe(|| Ok(targets[i].snapshot()?));
            let mut rect = s.window;
            rect.right += x - rect.left;
            rect.left = x;
            Member {
                entry: Entry {
                    attachment: i as u64 + 1,
                    mapping_id: 1,
                    origin: [0, 0],
                    size: [s.client.width(), s.client.height()],
                },
                target: targets[i].clone(),
                destination: None,
                plan: ResizePlan::translation(&s, WorkArea::for_window(&targets[i]).unwrap(), rect)
                    .unwrap(),
            }
        };
        for (front, back) in [(0, 1), (1, 0)] {
            let members = [plan(front, 120), plan(back, 180)];
            let mut entered = false;
            observe(|| batch::apply(&members, || Ok(()), &mut entered));
            assert!(entered);
            let ack = observe(|| batch::readback(&members, front as u64 + 1, Placement::Arrange));
            assert_eq!(ack[0].origin, [0, 0]);
            assert_eq!(ack[1].origin, [60, 0]);
            assert_eq!(observe(|| Ok(targets[2].snapshot()?.window)), foreign);
        }
        let stale = [plan(0, 50), plan(1, 65)];
        let preserved = observe(|| Ok(targets[0].snapshot()?.window));
        // B is in front after the previous transaction. A read-only workspace
        // receipt must report B first even if the two viewers request A first.
        let observed = [plan(0, preserved.left), plan(1, 120)];
        assert!(batch::readback(&observed, 1, Placement::Arrange).is_err());
        let ack = observe(|| batch::readback(&observed, 1, Placement::Observe));
        assert_eq!(ack.iter().map(|e| e.attachment).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(ack[0].origin, [-60, 0]);
        assert_eq!(ack[1].origin, [0, 0]);
        // SAFETY: this thread still owns the live fixture window.
        unsafe {
            SetWindowPos(
                handles[1],
                None,
                27,
                33,
                0,
                0,
                SWP_NOZORDER | SWP_NOSIZE | SWP_NOACTIVATE,
            )
            .unwrap()
        };
        let mut entered = false;
        assert!(batch::readback(&observed, 1, Placement::Observe).is_err());
        assert!(batch::apply(&stale, || Ok(()), &mut entered).is_err());
        assert!(!entered);
        assert_eq!(observe(|| Ok(targets[0].snapshot()?.window)), preserved);
        for hwnd in handles {
            // SAFETY: all handles were created on this thread and remain live.
            unsafe { DestroyWindow(hwnd).unwrap() };
        }
    });
}
