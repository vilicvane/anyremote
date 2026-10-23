//! The only password input path is a non-echoing console; persisted bytes use machine DPAPI.
use super::*;
use windows::Win32::{Security::Cryptography::*, System::Console::*};

struct Secret(Vec<u16>);
impl Drop for Secret {
    fn drop(&mut self) {
        for value in &mut self.0 {
            // SAFETY: Volatile writes cover only our owned password allocation.
            unsafe {
                std::ptr::write_volatile(value, 0);
            }
        }
    }
}
pub fn protect(output: &Path) -> Result<()> {
    protected(output.parent().context("credential directory required")?)?;
    // SAFETY: The standard input handle is borrowed; console APIs verify it is a console.
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE)? };
    let mut mode = CONSOLE_MODE::default();
    // SAFETY: mode is writable; redirected input is deliberately rejected.
    unsafe {
        GetConsoleMode(input, &mut mode)?;
    }
    struct Restore(HANDLE, CONSOLE_MODE);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: Restore the same borrowed console's original flags.
            unsafe {
                let _ = SetConsoleMode(self.0, self.1);
            }
        }
    }
    let restore = Restore(input, mode);
    // SAFETY: Clearing echo preserves the console's other input mode flags.
    unsafe {
        SetConsoleMode(input, mode & !ENABLE_ECHO_INPUT)?;
    }
    eprint!("Password (not echoed): ");
    std::io::stderr().flush()?;
    let mut password = Secret(vec![0; 256]);
    let mut count = 0;
    // SAFETY: The owned buffer covers the specified number of UTF-16 units.
    unsafe {
        ReadConsoleW(input, password.0.as_mut_ptr().cast(), 256, &mut count, None)?;
    }
    eprintln!();
    drop(restore);
    let end = password.0[..count as usize]
        .iter()
        .position(|c| matches!(*c, 10 | 13))
        .context("password is too long or console line incomplete")?;
    ensure!(
        end > 0 && end < 255 && !password.0[..end].contains(&0),
        "password is empty, too long or contains NUL"
    );
    // Provider owns the terminator in its fixed native buffer; encrypted input contains text only.
    let input = CRYPT_INTEGER_BLOB {
        cbData: (end * 2) as u32,
        pbData: password.0.as_mut_ptr().cast(),
    };
    let mut encrypted = CRYPT_INTEGER_BLOB::default();
    // SAFETY: The plaintext buffer remains live; DPAPI returns a LocalAlloc-owned ciphertext.
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
            &mut encrypted,
        )?;
    }
    struct Cipher(CRYPT_INTEGER_BLOB);
    impl Drop for Cipher {
        fn drop(&mut self) {
            // SAFETY: The DPAPI allocation is freed exactly once.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.pbData.cast())));
            }
        }
    }
    let encrypted = Cipher(encrypted);
    // SAFETY: DPAPI initialized cbData ciphertext bytes in this live allocation.
    let bytes =
        unsafe { std::slice::from_raw_parts(encrypted.0.pbData, encrypted.0.cbData as usize) };
    new_file(output, bytes, "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)")?;
    Ok(())
}
