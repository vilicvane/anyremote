//! One IDD configuration shared by all APP views of an exclusive connection.
use super::*;
use anyremote_session::WorkspaceMonitor;
const GET: u32 = (0x22 << 16) | (2 << 14) | (0x812 << 2);
const SET: u32 = (0x22 << 16) | (2 << 14) | (0x813 << 2);
type Paths = [u32; 2 + MAX_PATHS * 5];

fn request(monitors: &[WorkspaceMonitor]) -> Paths {
    let mut paths = Paths::default();
    paths[0] = 1;
    paths[1] = monitors.len() as u32;
    for (dst, m) in paths[2..].as_chunks_mut::<5>().0.iter_mut().zip(monitors) {
        let [l, t, r, b] = m.bounds;
        dst.copy_from_slice(&[
            l as u32,
            t as u32,
            (r - l) as u32,
            (b - t) as u32,
            (m.dpi * 100 + 48) / 96,
        ]);
    }
    paths
}

fn read(adapter: &Adapter) -> Result<Paths> {
    let mut current = Paths::default();
    let mut len = 0;
    // SAFETY: this session-bound device fills one fixed-size, initialized output buffer.
    unsafe {
        DeviceIoControl(
            adapter.device.0,
            GET,
            None,
            0,
            Some(current.as_mut_ptr().cast()),
            size_of_val(&current) as u32,
            Some(&mut len),
            None,
        )?;
    }
    ensure!(
        len as usize == size_of_val(&current) && current[0] == 1 && (1..=4).contains(&current[1]),
        "invalid remote IDD layout"
    );
    Ok(current)
}

pub(crate) struct TwinDisplays {
    pub(crate) connection: u64,
    adapter: Adapter,
    original: Paths,
    last: Paths,
}

impl TwinDisplays {
    pub(crate) fn open(authority: &Authority, connection: u64) -> Result<Self> {
        let grant = authority
            .remote_display_grant()?
            .context("exclusive remote display required")?;
        let adapter = Adapter::open(authority, grant)?;
        let original = read(&adapter)?;
        Ok(Self {
            connection,
            adapter,
            original,
            last: original,
        })
    }

    pub(crate) fn apply(
        &mut self,
        authority: &Authority,
        monitors: &[WorkspaceMonitor],
    ) -> Result<()> {
        let wanted = request(monitors);
        authority.verify_display_grant(&self.adapter.grant, false)?;
        ensure!(
            read(&self.adapter)? == self.last,
            "remote display configuration changed externally"
        );
        if self.last != wanted {
            self.adapter.submit(authority, SET, &wanted, false)?;
            self.last = wanted;
        }
        self.verify(authority, &wanted, false)
    }

    fn verify(&mut self, authority: &Authority, expected: &Paths, cleanup: bool) -> Result<()> {
        let observed = self.adapter.layout(authority, cleanup)?;
        let matches = observed.0.len() == expected[1] as usize
            && observed
                .0
                .iter()
                .zip(expected[2..].as_chunks::<5>().0)
                .all(|(path, p)| {
                    let s = &path.snapshot;
                    let b = s.bounds;
                    s.primary == (path.connector == 0)
                        && b.left == p[0] as i32
                        && b.top == p[1] as i32
                        && b.width() == p[2]
                        && b.height() == p[3]
                        && s.dpi == [(p[4] * 96 + 50) / 100; 2]
                });
        ensure!(matches, anyremote_windows_control::Error::StateChanged);
        Ok(())
    }

    pub(crate) fn restore(&mut self, authority: &Authority) -> Result<()> {
        authority.verify_display_grant(&self.adapter.grant, true)?;
        if read(&self.adapter)? != self.last {
            return Ok(());
        }
        if self.last != self.original {
            self.adapter.submit(authority, SET, &self.original, true)?;
            self.last = self.original;
        }
        let original = self.original;
        self.verify(authority, &original, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_keeps_negative_origins_and_per_monitor_extents_in_driver_order() {
        let monitors = [
            WorkspaceMonitor {
                bounds: [0, 0, 3840, 2160],
                work: [0, 0, 3840, 2064],
                dpi: 192,
            },
            WorkspaceMonitor {
                bounds: [-1024, 450, 0, 1218],
                work: [-1024, 450, 0, 1170],
                dpi: 120,
            },
        ];
        let wire = request(&monitors);
        assert_eq!(&wire[..7], &[1, 2, 0, 0, 3840, 2160, 200]);
        assert_eq!(wire[7] as i32, -1024);
        assert_eq!(&wire[8..12], &[450, 1024, 768, 125]);
        assert_eq!(&wire[12..], &[0; 10]);
    }
}
