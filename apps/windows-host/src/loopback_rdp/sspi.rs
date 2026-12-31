//! Windows native `Secur32.dll` `CREDSSP` SSPI outbound client and DPAPI
//! LocalMachine password decryption with volatile zeroization on drop.

#![allow(non_camel_case_types, non_snake_case, clippy::upper_case_acronyms)]

use std::{
    ffi::c_void,
    io::{self, Read, Write},
    net::TcpStream,
    path::Path,
    ptr,
};

type SECURITY_STATUS = i32;
type ULONG = u32;
type DWORD = u32;

const SEC_E_OK: SECURITY_STATUS = 0;
const SEC_I_CONTINUE_NEEDED: SECURITY_STATUS = 0x0009_0312;
const SEC_I_COMPLETE_NEEDED: SECURITY_STATUS = 0x0009_0313;
const SEC_I_COMPLETE_AND_CONTINUE: SECURITY_STATUS = 0x0009_0314;
const SEC_I_CONTEXT_EXPIRED: SECURITY_STATUS = 0x0009_0317;
const SEC_I_RENEGOTIATE: SECURITY_STATUS = 0x0009_0321;
const SEC_E_INCOMPLETE_MESSAGE: SECURITY_STATUS = -2146893032; // 0x80090318
const SEC_E_LOGON_DENIED: SECURITY_STATUS = -2146893044; // 0x8009030C
const SEC_E_NO_CREDENTIALS: SECURITY_STATUS = -2146893042; // 0x8009030E

const SECPKG_CRED_OUTBOUND: ULONG = 0x0000_0002;
const SECURITY_NATIVE_DREP: ULONG = 0x0000_0010;

const SECBUFFER_VERSION: ULONG = 0;
const SECBUFFER_EMPTY: ULONG = 0;
const SECBUFFER_DATA: ULONG = 1;
const SECBUFFER_TOKEN: ULONG = 2;
const SECBUFFER_EXTRA: ULONG = 5;
const SECBUFFER_STREAM_TRAILER: ULONG = 6;
const SECBUFFER_STREAM_HEADER: ULONG = 7;

const ISC_REQ_DELEGATE: ULONG = 0x0000_0001;
const ISC_REQ_REPLAY_DETECT: ULONG = 0x0000_0004;
const ISC_REQ_SEQUENCE_DETECT: ULONG = 0x0000_0008;
const ISC_REQ_CONFIDENTIALITY: ULONG = 0x0000_0010;
const ISC_REQ_USE_SUPPLIED_CREDS: ULONG = 0x0000_0080;
const ISC_REQ_ALLOCATE_MEMORY: ULONG = 0x0000_0100;
const ISC_REQ_EXTENDED_ERROR: ULONG = 0x0000_4000;
const ISC_REQ_STREAM: ULONG = 0x0000_8000;

const SECPKG_ATTR_STREAM_SIZES: ULONG = 4;

const SCHANNEL_CRED_VERSION: DWORD = 4;
const SCH_CRED_MANUAL_CRED_VALIDATION: DWORD = 0x0000_0008;
const SCH_CRED_NO_DEFAULT_CREDS: DWORD = 0x0000_0010;

const SEC_WINNT_AUTH_IDENTITY_UNICODE: ULONG = 0x0000_0002;
const CREDSSP_PASSWORD_CREDS: u32 = 2;
const CREDSSP_SUBMIT_BUFFER_BOTH: u32 = 50;

const CRYPTPROTECT_UI_FORBIDDEN: DWORD = 0x01;
const MAX_ENCRYPTED_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const MAX_DECRYPTED_BUFFER_BYTES: usize = 4 * 1024 * 1024;

#[repr(C)]
#[derive(Default, Copy, Clone)]
struct SecHandle {
    dwLower: usize,
    dwUpper: usize,
}

#[repr(C)]
#[derive(Default, Copy, Clone)]
struct TimeStamp {
    LowPart: u32,
    HighPart: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct SecBuffer {
    cbBuffer: ULONG,
    BufferType: ULONG,
    pvBuffer: *mut c_void,
}

impl Default for SecBuffer {
    fn default() -> Self {
        Self {
            cbBuffer: 0,
            BufferType: SECBUFFER_EMPTY,
            pvBuffer: ptr::null_mut(),
        }
    }
}

#[repr(C)]
struct SecBufferDesc {
    ulVersion: ULONG,
    cBuffers: ULONG,
    pBuffers: *mut SecBuffer,
}

#[repr(C)]
#[derive(Default, Copy, Clone, Debug)]
struct SecPkgContext_StreamSizes {
    cbHeader: ULONG,
    cbTrailer: ULONG,
    cbMaximumMessage: ULONG,
    cBuffers: ULONG,
    cbBlockSize: ULONG,
}

#[repr(C)]
struct SEC_WINNT_AUTH_IDENTITY_W {
    User: *mut u16,
    UserLength: ULONG,
    Domain: *mut u16,
    DomainLength: ULONG,
    Password: *mut u16,
    PasswordLength: ULONG,
    Flags: ULONG,
}

#[repr(C)]
struct SCHANNEL_CRED {
    dwVersion: DWORD,
    cCreds: DWORD,
    paCred: *mut c_void,
    hRootStore: *mut c_void,
    cMappers: DWORD,
    aphMappers: *mut c_void,
    cSupportedAlgs: DWORD,
    palgSupportedAlgs: *mut c_void,
    grbitEnabledProtocols: DWORD,
    dwMinimumCipherStrength: DWORD,
    dwMaximumCipherStrength: DWORD,
    dwSessionLifespan: DWORD,
    dwFlags: DWORD,
    dwCredFormat: DWORD,
}

impl Default for SCHANNEL_CRED {
    fn default() -> Self {
        Self {
            dwVersion: SCHANNEL_CRED_VERSION,
            cCreds: 0,
            paCred: ptr::null_mut(),
            hRootStore: ptr::null_mut(),
            cMappers: 0,
            aphMappers: ptr::null_mut(),
            cSupportedAlgs: 0,
            palgSupportedAlgs: ptr::null_mut(),
            grbitEnabledProtocols: 0,
            dwMinimumCipherStrength: 0,
            dwMaximumCipherStrength: 0,
            dwSessionLifespan: 0,
            dwFlags: SCH_CRED_MANUAL_CRED_VALIDATION | SCH_CRED_NO_DEFAULT_CREDS,
            dwCredFormat: 0,
        }
    }
}

#[repr(C)]
struct CREDSSP_CRED {
    Type: u32,
    pSchannelCred: *mut c_void,
    pSpnegoCred: *mut c_void,
}

#[repr(C)]
struct CRYPT_INTEGER_BLOB {
    cbData: DWORD,
    pbData: *mut u8,
}

#[link(name = "secur32")]
unsafe extern "system" {
    fn AcquireCredentialsHandleW(
        pszPrincipal: *const u16,
        pszPackage: *const u16,
        fCredentialUse: ULONG,
        pvLogonId: *mut c_void,
        pAuthData: *mut c_void,
        pGetKeyFn: *mut c_void,
        pvGetKeyArgument: *mut c_void,
        phCredential: *mut SecHandle,
        ptsExpiry: *mut TimeStamp,
    ) -> SECURITY_STATUS;

    fn InitializeSecurityContextW(
        phCredential: *mut SecHandle,
        phContext: *mut SecHandle,
        pszTargetName: *const u16,
        fContextReq: ULONG,
        Reserved1: ULONG,
        TargetDataRep: ULONG,
        pInput: *mut SecBufferDesc,
        Reserved2: ULONG,
        phNewContext: *mut SecHandle,
        pOutput: *mut SecBufferDesc,
        pfContextAttr: *mut ULONG,
        ptsExpiry: *mut TimeStamp,
    ) -> SECURITY_STATUS;

    fn CompleteAuthToken(phContext: *mut SecHandle, pToken: *mut SecBufferDesc) -> SECURITY_STATUS;

    fn QueryContextAttributesW(
        phContext: *mut SecHandle,
        ulAttribute: ULONG,
        pBuffer: *mut c_void,
    ) -> SECURITY_STATUS;

    fn EncryptMessage(
        phContext: *mut SecHandle,
        fQOP: ULONG,
        pMessage: *mut SecBufferDesc,
        MessageSeqNo: ULONG,
    ) -> SECURITY_STATUS;

    fn DecryptMessage(
        phContext: *mut SecHandle,
        pMessage: *mut SecBufferDesc,
        MessageSeqNo: ULONG,
        pfQOP: *mut ULONG,
    ) -> SECURITY_STATUS;

    fn FreeContextBuffer(pvContextBuffer: *mut c_void) -> SECURITY_STATUS;
    fn DeleteSecurityContext(phContext: *mut SecHandle) -> SECURITY_STATUS;
    fn FreeCredentialsHandle(phCredential: *mut SecHandle) -> SECURITY_STATUS;
}

#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptUnprotectData(
        pDataIn: *const CRYPT_INTEGER_BLOB,
        ppszDataDescr: *mut *mut u16,
        pOptionalEntropy: *const CRYPT_INTEGER_BLOB,
        pvReserved: *mut c_void,
        pPromptStruct: *mut c_void,
        dwFlags: DWORD,
        pDataOut: *mut CRYPT_INTEGER_BLOB,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(hMem: *mut c_void) -> *mut c_void;
}

/// UTF-16LE password buffer scrubbed with volatile writes on drop.
pub(crate) struct ZeroizingSecret(Vec<u16>);

impl ZeroizingSecret {
    /// Wrap raw UTF-16 code units (trailing NULs are stripped).
    fn from_utf16(mut words: Vec<u16>) -> Self {
        while words.last() == Some(&0) {
            words.pop();
        }
        Self(words)
    }

    #[cfg(test)]
    pub(crate) fn from_str_for_test(text: &str) -> Self {
        Self::from_utf16(text.encode_utf16().collect())
    }

    /// Return a NUL-terminated copy for SSPI FFI; caller must scrub its copy.
    fn to_wide_nul(&self) -> Vec<u16> {
        let mut out = Vec::with_capacity(self.0.len() + 1);
        out.extend_from_slice(&self.0);
        out.push(0);
        out
    }
}

impl Drop for ZeroizingSecret {
    fn drop(&mut self) {
        scrub_u16(&mut self.0);
    }
}

fn scrub_u16(words: &mut [u16]) {
    for word in words {
        // SAFETY: valid mutable reference inside owned slice.
        unsafe { ptr::write_volatile(word, 0) };
    }
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Decrypt a LocalMachine DPAPI UTF-16LE password blob (`credential.dpapi`).
pub(crate) fn unprotect_dpapi_password(path: &Path) -> io::Result<ZeroizingSecret> {
    let data = std::fs::read(path)?;
    if data.is_empty() || data.len() > 65_536 {
        return Err(io::Error::other("invalid DPAPI credential blob size"));
    }

    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as DWORD,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };

    // SAFETY: input blob points to live bytes; output buffer is freed via LocalFree below.
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            ptr::null_mut(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: CryptUnprotectData populated output.pbData..cbData; scrubbed before LocalFree.
    let secret = unsafe {
        let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
        let words: Vec<u16> = slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        for i in 0..output.cbData as usize {
            output.pbData.add(i).write_volatile(0);
        }
        LocalFree(output.pbData.cast());
        ZeroizingSecret::from_utf16(words)
    };
    Ok(secret)
}

/// Format actionable CredSSP SSPI errors without leaking credentials.
fn format_sspi_failure(round: u32, status: SECURITY_STATUS) -> io::Error {
    let code = status as u32;
    let detail = match status {
        SEC_E_LOGON_DENIED => {
            format!("Windows 登录凭据认证失败（0x{code:08X}），请重新核对账户与密码。")
        }
        SEC_E_NO_CREDENTIALS => {
            format!("未提供可用的 Windows 登录凭据（0x{code:08X}）。")
        }
        _ => format!("CredSSP 握手在第 {round} 轮失败（0x{code:08X}）。"),
    };
    io::Error::other(detail)
}

/// Encrypted TLS/CredSSP stream wrapping a local loopback `TcpStream`.
///
/// After the blocking CredSSP handshake succeeds, callers may switch the
/// underlying `TcpStream` to non-blocking mode and drive reads/writes from a
/// `WSAEventSelect` event loop via [`Self::pump_read_nonblocking`] and
/// [`Self::write_all_encrypted`].
pub(crate) struct CredSspStream {
    tcp: TcpStream,
    cred: SecHandle,
    ctx: SecHandle,
    sizes: SecPkgContext_StreamSizes,
    enc_buf: Vec<u8>,
    dec_buf: Vec<u8>,
    dec_pos: usize,
    _spn: Vec<u16>,
}

impl Drop for CredSspStream {
    fn drop(&mut self) {
        // SAFETY: releases owned SSPI security context and credentials handle once.
        unsafe {
            DeleteSecurityContext(&mut self.ctx);
            FreeCredentialsHandle(&mut self.cred);
        }
    }
}

impl CredSspStream {
    /// Complete a blocking outbound Windows `CREDSSP` handshake on `tcp`.
    pub(crate) fn connect(
        mut tcp: TcpStream,
        target_spn: &str,
        domain: &str,
        user: &str,
        password: &ZeroizingSecret,
    ) -> io::Result<Self> {
        let mut user_w = to_wide_nul(user);
        let mut domain_w = to_wide_nul(domain);
        let mut pass_w = password.to_wide_nul();

        let mut auth_id = SEC_WINNT_AUTH_IDENTITY_W {
            User: user_w.as_mut_ptr(),
            UserLength: (user_w.len() - 1) as ULONG,
            Domain: domain_w.as_mut_ptr(),
            DomainLength: (domain_w.len() - 1) as ULONG,
            Password: pass_w.as_mut_ptr(),
            PasswordLength: (pass_w.len() - 1) as ULONG,
            Flags: SEC_WINNT_AUTH_IDENTITY_UNICODE,
        };
        let mut schannel = SCHANNEL_CRED::default();
        let pkg = to_wide_nul("CREDSSP");
        let spn = to_wide_nul(target_spn);

        let mut cred = SecHandle::default();
        let mut expiry = TimeStamp::default();

        let attempts: [(u32, bool); 3] = [
            (CREDSSP_SUBMIT_BUFFER_BOTH, true),
            (CREDSSP_PASSWORD_CREDS, true),
            (0, false),
        ];
        let mut acquired = false;
        let mut last_status = 0;

        for (submit_type, wrap) in attempts {
            let mut credssp = CREDSSP_CRED {
                Type: submit_type,
                pSchannelCred: (&raw mut schannel).cast(),
                pSpnegoCred: (&raw mut auth_id).cast(),
            };
            let auth_ptr = if wrap {
                (&raw mut credssp).cast()
            } else {
                (&raw mut auth_id).cast()
            };
            // SAFETY: pointers remain valid for the duration of AcquireCredentialsHandleW.
            let st = unsafe {
                AcquireCredentialsHandleW(
                    ptr::null(),
                    pkg.as_ptr(),
                    SECPKG_CRED_OUTBOUND,
                    ptr::null_mut(),
                    auth_ptr,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut cred,
                    &mut expiry,
                )
            };
            if st == SEC_E_OK {
                acquired = true;
                break;
            }
            last_status = st;
        }

        scrub_u16(&mut pass_w);

        if !acquired {
            return Err(io::Error::other(format!(
                "AcquireCredentialsHandleW(CREDSSP) 失败（0x{:08X}）",
                last_status as u32
            )));
        }

        let mut ctx = SecHandle::default();
        let mut has_ctx = false;
        let mut enc_buf = Vec::<u8>::with_capacity(16_384);
        // ISC_REQ_DELEGATE is mandatory so CredSSP delegates TSCredentials in
        // round 5 for automatic winlogon session unlock; ISC_REQ_MUTUAL_AUTH is
        // intentionally omitted because loopback TermService uses a self-signed cert.
        let flags = ISC_REQ_ALLOCATE_MEMORY
            | ISC_REQ_CONFIDENTIALITY
            | ISC_REQ_DELEGATE
            | ISC_REQ_EXTENDED_ERROR
            | ISC_REQ_REPLAY_DETECT
            | ISC_REQ_SEQUENCE_DETECT
            | ISC_REQ_STREAM
            | ISC_REQ_USE_SUPPLIED_CREDS;
        let mut out_attr = 0u32;
        let mut round = 0u32;

        loop {
            round += 1;
            if round > 32 {
                // SAFETY: clean up handles before returning error.
                unsafe {
                    if has_ctx {
                        DeleteSecurityContext(&mut ctx);
                    }
                    FreeCredentialsHandle(&mut cred);
                }
                return Err(io::Error::other("CredSSP 握手超过最大轮次"));
            }

            let mut in_bufs = [
                SecBuffer {
                    cbBuffer: enc_buf.len() as ULONG,
                    BufferType: SECBUFFER_TOKEN,
                    pvBuffer: enc_buf.as_mut_ptr().cast(),
                },
                SecBuffer::default(),
            ];
            let mut in_desc = SecBufferDesc {
                ulVersion: SECBUFFER_VERSION,
                cBuffers: 2,
                pBuffers: in_bufs.as_mut_ptr(),
            };
            let mut out_buf = SecBuffer {
                cbBuffer: 0,
                BufferType: SECBUFFER_TOKEN,
                pvBuffer: ptr::null_mut(),
            };
            let mut out_desc = SecBufferDesc {
                ulVersion: SECBUFFER_VERSION,
                cBuffers: 1,
                pBuffers: &mut out_buf,
            };

            // SAFETY: valid SSPI handles, SPN, and descriptor buffers for this handshake round.
            let status = unsafe {
                InitializeSecurityContextW(
                    &mut cred,
                    if has_ctx { &mut ctx } else { ptr::null_mut() },
                    spn.as_ptr(),
                    flags,
                    0,
                    SECURITY_NATIVE_DREP,
                    if has_ctx {
                        &mut in_desc
                    } else {
                        ptr::null_mut()
                    },
                    0,
                    &mut ctx,
                    &mut out_desc,
                    &mut out_attr,
                    &mut expiry,
                )
            };

            if status == SEC_E_INCOMPLETE_MESSAGE {
                let mut tmp = [0u8; 8192];
                let n = tcp.read(&mut tmp)?;
                if n == 0 {
                    // SAFETY: clean up SSPI handles on premature EOF.
                    unsafe {
                        if has_ctx {
                            DeleteSecurityContext(&mut ctx);
                        }
                        FreeCredentialsHandle(&mut cred);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "CredSSP 握手期间连接提前关闭",
                    ));
                }
                enc_buf.extend_from_slice(&tmp[..n]);
                continue;
            }

            if status == SEC_I_COMPLETE_NEEDED || status == SEC_I_COMPLETE_AND_CONTINUE {
                // SAFETY: completes the context token in out_desc before sending.
                let cst = unsafe { CompleteAuthToken(&mut ctx, &mut out_desc) };
                if cst != SEC_E_OK {
                    if !out_buf.pvBuffer.is_null() {
                        // SAFETY: frees SSPI-allocated output token buffer.
                        unsafe { FreeContextBuffer(out_buf.pvBuffer) };
                    }
                    // SAFETY: clean up SSPI handles on error.
                    unsafe {
                        DeleteSecurityContext(&mut ctx);
                        FreeCredentialsHandle(&mut cred);
                    }
                    return Err(io::Error::other(format!(
                        "CompleteAuthToken 失败（0x{:08X}）",
                        cst as u32
                    )));
                }
            }

            if !out_buf.pvBuffer.is_null() && out_buf.cbBuffer > 0 {
                // SAFETY: SSPI allocated cbBuffer valid bytes; freed immediately after write.
                let write_res = unsafe {
                    let slice = std::slice::from_raw_parts(
                        out_buf.pvBuffer as *const u8,
                        out_buf.cbBuffer as usize,
                    );
                    let res = tcp.write_all(slice).and_then(|()| tcp.flush());
                    FreeContextBuffer(out_buf.pvBuffer);
                    res
                };
                if let Err(err) = write_res {
                    // SAFETY: clean up SSPI handles on write error.
                    unsafe {
                        DeleteSecurityContext(&mut ctx);
                        FreeCredentialsHandle(&mut cred);
                    }
                    return Err(err);
                }
            }

            if has_ctx {
                if in_bufs[1].BufferType == SECBUFFER_EXTRA && in_bufs[1].cbBuffer > 0 {
                    let extra = in_bufs[1].cbBuffer as usize;
                    let start = enc_buf.len().saturating_sub(extra);
                    enc_buf.drain(..start);
                } else {
                    enc_buf.clear();
                }
            }
            has_ctx = true;

            if status == SEC_E_OK || status == SEC_I_COMPLETE_NEEDED {
                break;
            }
            if status != SEC_I_CONTINUE_NEEDED && status != SEC_I_COMPLETE_AND_CONTINUE {
                // SAFETY: clean up SSPI handles on authentication failure.
                unsafe {
                    DeleteSecurityContext(&mut ctx);
                    FreeCredentialsHandle(&mut cred);
                }
                return Err(format_sspi_failure(round, status));
            }

            if enc_buf.is_empty() {
                let mut tmp = [0u8; 8192];
                let n = tcp.read(&mut tmp)?;
                if n == 0 {
                    // SAFETY: clean up SSPI handles on EOF waiting for server token.
                    unsafe {
                        DeleteSecurityContext(&mut ctx);
                        FreeCredentialsHandle(&mut cred);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "等待 CredSSP 服务端响应时连接关闭",
                    ));
                }
                enc_buf.extend_from_slice(&tmp[..n]);
            }
        }

        let mut sizes = SecPkgContext_StreamSizes::default();
        // SAFETY: queries stream header/trailer/maximum message sizes from established context.
        let qst = unsafe {
            QueryContextAttributesW(&mut ctx, SECPKG_ATTR_STREAM_SIZES, (&raw mut sizes).cast())
        };
        if qst != SEC_E_OK {
            // SAFETY: clean up SSPI handles if stream size query fails.
            unsafe {
                DeleteSecurityContext(&mut ctx);
                FreeCredentialsHandle(&mut cred);
            }
            return Err(io::Error::other(format!(
                "QueryContextAttributesW(STREAM_SIZES) 失败（0x{:08X}）",
                qst as u32
            )));
        }

        Ok(Self {
            tcp,
            cred,
            ctx,
            sizes,
            enc_buf,
            dec_buf: Vec::with_capacity(32_768),
            dec_pos: 0,
            _spn: spn,
        })
    }

    pub(crate) fn tcp(&self) -> &TcpStream {
        &self.tcp
    }

    /// Plaintext bytes currently buffered and awaiting RDP frame parsing.
    pub(crate) fn buffered_plaintext(&self) -> &[u8] {
        &self.dec_buf[self.dec_pos..]
    }

    /// Consume `count` bytes from the front of the plaintext buffer.
    pub(crate) fn consume_plaintext(&mut self, count: usize) {
        self.dec_pos = (self.dec_pos + count).min(self.dec_buf.len());
        if self.dec_pos == self.dec_buf.len() {
            self.dec_buf.clear();
            self.dec_pos = 0;
        } else if self.dec_pos >= 65_536 {
            self.dec_buf.drain(..self.dec_pos);
            self.dec_pos = 0;
        }
    }

    /// Encrypt and write `data` to the underlying socket, retrying briefly on
    /// transient non-blocking `WouldBlock` conditions.
    pub(crate) fn write_all_encrypted(&mut self, mut data: &[u8]) -> io::Result<()> {
        let max_msg = (self.sizes.cbMaximumMessage as usize).max(1);
        let hdr = self.sizes.cbHeader as usize;
        let trl = self.sizes.cbTrailer as usize;

        while !data.is_empty() {
            let chunk_len = data.len().min(max_msg);
            let mut buf = vec![0u8; hdr + chunk_len + trl];
            buf[hdr..hdr + chunk_len].copy_from_slice(&data[..chunk_len]);

            let mut sbufs = [
                SecBuffer {
                    cbBuffer: hdr as ULONG,
                    BufferType: SECBUFFER_STREAM_HEADER,
                    pvBuffer: buf.as_mut_ptr().cast(),
                },
                SecBuffer {
                    cbBuffer: chunk_len as ULONG,
                    BufferType: SECBUFFER_DATA,
                    // SAFETY: hdr <= buf.len() and hdr + chunk_len <= buf.len().
                    pvBuffer: unsafe { buf.as_mut_ptr().add(hdr) }.cast(),
                },
                SecBuffer {
                    cbBuffer: trl as ULONG,
                    BufferType: SECBUFFER_STREAM_TRAILER,
                    // SAFETY: hdr + chunk_len + trl == buf.len().
                    pvBuffer: unsafe { buf.as_mut_ptr().add(hdr + chunk_len) }.cast(),
                },
                SecBuffer::default(),
            ];
            let mut desc = SecBufferDesc {
                ulVersion: SECBUFFER_VERSION,
                cBuffers: 4,
                pBuffers: sbufs.as_mut_ptr(),
            };

            // SAFETY: encrypts in-place inside buf using established SSPI context.
            let st = unsafe { EncryptMessage(&mut self.ctx, 0, &mut desc, 0) };
            if st != SEC_E_OK {
                return Err(io::Error::other(format!(
                    "EncryptMessage 失败（0x{:08X}）",
                    st as u32
                )));
            }

            let total = (sbufs[0].cbBuffer + sbufs[1].cbBuffer + sbufs[2].cbBuffer) as usize;
            write_all_resilient(&mut self.tcp, &buf[..total])?;
            data = &data[chunk_len..];
        }
        Ok(())
    }

    /// Blocking read of at least one decrypted TLS record into `dec_buf`
    /// (used during the initial synchronous MCS/ChannelJoin/ClientInfo setup).
    /// Returns `Ok(false)` on clean EOF.
    pub(crate) fn pump_read_blocking(&mut self) -> io::Result<bool> {
        loop {
            if let Some(got_record) = self.try_decrypt_one()? {
                return Ok(got_record);
            }
            let mut tmp = [0u8; 16_384];
            let n = self.tcp.read(&mut tmp)?;
            if n == 0 {
                return Ok(false);
            }
            if self.enc_buf.len() + n > MAX_ENCRYPTED_BUFFER_BYTES {
                return Err(io::Error::other("CredSSP 密文缓冲区超限"));
            }
            self.enc_buf.extend_from_slice(&tmp[..n]);
        }
    }

    /// Non-blocking drain of all currently readable socket bytes and complete
    /// TLS records into `dec_buf` (used inside the `WSAEventSelect` loop).
    /// Returns `Ok(false)` on clean EOF/close-notify, `Ok(true)` when drained to `WouldBlock`.
    pub(crate) fn pump_read_nonblocking(&mut self) -> io::Result<bool> {
        loop {
            // Drain any already-buffered ciphertext records first.
            while let Some(alive) = self.try_decrypt_one()? {
                if !alive {
                    return Ok(false);
                }
            }

            let mut tmp = [0u8; 16_384];
            match self.tcp.read(&mut tmp) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    if self.enc_buf.len() + n > MAX_ENCRYPTED_BUFFER_BYTES {
                        return Err(io::Error::other("CredSSP 密文缓冲区超限"));
                    }
                    self.enc_buf.extend_from_slice(&tmp[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(e) => return Err(e),
            }
        }
    }

    /// Attempt to decrypt one TLS record from `enc_buf` into `dec_buf`.
    /// - `Ok(Some(true))`: decrypted a record (plaintext appended to `dec_buf`).
    /// - `Ok(Some(false))`: TLS close-notify (`SEC_I_CONTEXT_EXPIRED`).
    /// - `Ok(None)`: need more ciphertext bytes from the socket.
    fn try_decrypt_one(&mut self) -> io::Result<Option<bool>> {
        if self.enc_buf.is_empty() {
            return Ok(None);
        }
        let mut sbufs = [
            SecBuffer {
                cbBuffer: self.enc_buf.len() as ULONG,
                BufferType: SECBUFFER_DATA,
                pvBuffer: self.enc_buf.as_mut_ptr().cast(),
            },
            SecBuffer::default(),
            SecBuffer::default(),
            SecBuffer::default(),
        ];
        let mut desc = SecBufferDesc {
            ulVersion: SECBUFFER_VERSION,
            cBuffers: 4,
            pBuffers: sbufs.as_mut_ptr(),
        };
        let mut qop = 0u32;

        // SAFETY: decrypts in-place inside self.enc_buf using established SSPI context.
        let st = unsafe { DecryptMessage(&mut self.ctx, &mut desc, 0, &mut qop) };
        if st == SEC_E_INCOMPLETE_MESSAGE {
            return Ok(None);
        }
        if st == SEC_I_CONTEXT_EXPIRED {
            self.enc_buf.clear();
            return Ok(Some(false));
        }
        if st != SEC_E_OK && st != SEC_I_RENEGOTIATE {
            return Err(io::Error::other(format!(
                "DecryptMessage 失败（0x{:08X}）",
                st as u32
            )));
        }

        let mut data_slice: Option<(usize, usize)> = None;
        let mut extra_len: usize = 0;
        let base = self.enc_buf.as_ptr() as usize;
        for b in &sbufs {
            if b.BufferType == SECBUFFER_DATA && b.cbBuffer > 0 && !b.pvBuffer.is_null() {
                let off = (b.pvBuffer as usize) - base;
                data_slice = Some((off, b.cbBuffer as usize));
            } else if b.BufferType == SECBUFFER_EXTRA && b.cbBuffer > 0 {
                extra_len = b.cbBuffer as usize;
            }
        }

        if let Some((off, len)) = data_slice {
            if self.dec_buf.len().saturating_sub(self.dec_pos) + len > MAX_DECRYPTED_BUFFER_BYTES {
                return Err(io::Error::other("CredSSP 明文缓冲区超限"));
            }
            self.dec_buf
                .extend_from_slice(&self.enc_buf[off..off + len]);
        }

        if extra_len > 0 {
            let start = self.enc_buf.len().saturating_sub(extra_len);
            self.enc_buf.drain(..start);
        } else {
            self.enc_buf.clear();
        }

        Ok(Some(true))
    }
}

fn write_all_resilient(tcp: &mut TcpStream, mut buf: &[u8]) -> io::Result<()> {
    let mut retries = 0u32;
    while !buf.is_empty() {
        match tcp.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "loopback RDP socket write returned 0 bytes",
                ));
            }
            Ok(n) => {
                buf = &buf[n..];
                retries = 0;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                retries += 1;
                if retries > 500 {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "loopback RDP socket write timed out",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
