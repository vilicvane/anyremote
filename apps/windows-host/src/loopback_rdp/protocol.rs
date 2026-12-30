//! Pure wire encoders and parsers for `[MS-RDPBCGR]`, `[MS-RDPEDYC]`,
//! `[MS-RDPEGFX]`, and `[MS-RDPEDISP]`.

use serde::{Deserialize, Serialize};
use std::io;

pub(crate) const PROTOCOL_HYBRID: u32 = 0x0000_0002;
pub(crate) const ERRINFO_DISCONNECTED_BY_OTHERCONNECTION: u32 = 0x0000_0005;
pub(crate) const DISPLAY_CONTROL_CHANNEL_NAME: &str = "Microsoft::Windows::RDS::DisplayControl";
pub(crate) const GRAPHICS_CHANNEL_NAME: &str = "Microsoft::Windows::RDS::Graphics";
pub(crate) const AUDIO_PLAYBACK_DVC_CHANNEL_NAME: &str = "AUDIO_PLAYBACK_DVC";
pub(crate) const WEBAUTHN_CHANNEL_NAME: &str = "WebAuthN_Channel";

pub(crate) const DYNVC_MAX_DATA_CHUNK: usize = 1580;

const CHANNEL_FLAG_FIRST: u32 = 0x0000_0001;
const CHANNEL_FLAG_LAST: u32 = 0x0000_0002;
const RDPSND_MAX_CONTROL_PDU_BYTES: usize = 64 * 1024;
const SNDC_WAVE: u8 = 0x02;
const SNDC_WAVECONFIRM: u8 = 0x05;
const SNDC_TRAINING: u8 = 0x06;
const SNDC_FORMATS: u8 = 0x07;
const SNDC_QUALITYMODE: u8 = 0x0C;
const SNDC_WAVE2: u8 = 0x0D;
const WAVE_FORMAT_PCM: u16 = 0x0001;

const RDPDR_MAX_CONTROL_PDU_BYTES: usize = 64 * 1024;
const RDPDR_CTYP_CORE: u16 = 0x4472;
const PAKID_CORE_SERVER_ANNOUNCE: u16 = 0x496E;
const PAKID_CORE_CLIENTID_CONFIRM: u16 = 0x4343;
const PAKID_CORE_CLIENT_NAME: u16 = 0x434E;
const PAKID_CORE_DEVICELIST_ANNOUNCE: u16 = 0x4441;
const PAKID_CORE_SERVER_CAPABILITY: u16 = 0x5350;
const PAKID_CORE_CLIENT_CAPABILITY: u16 = 0x4350;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct McsChannels {
    pub(crate) global: u16,
    pub(crate) drdynvc: Option<u16>,
    pub(crate) rdpsnd: Option<u16>,
    pub(crate) rdpdr: Option<u16>,
}

/// One virtual monitor requested via `MS-RDPEDISP` `DISPLAYCONTROL_MONITOR_LAYOUT_PDU`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DisplayMonitorSpec {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) scale_percent: u32,
    pub(crate) primary: bool,
}

impl DisplayMonitorSpec {
    /// Normalize coordinates, even width, bounds, and primary monitor flag per `[MS-RDPEDISP]`.
    pub(crate) fn normalize_layout(monitors: &[Self]) -> io::Result<Vec<Self>> {
        if monitors.is_empty() || monitors.len() > 16 {
            return Err(io::Error::other(format!(
                "invalid MS-RDPEDISP monitor count: {}",
                monitors.len()
            )));
        }

        let primary_idx = monitors
            .iter()
            .position(|m| m.primary)
            .or_else(|| monitors.iter().position(|m| m.left == 0 && m.top == 0))
            .unwrap_or(0);

        let origin_x = monitors[primary_idx].left;
        let origin_y = monitors[primary_idx].top;

        let mut out = Vec::with_capacity(monitors.len());
        for (idx, m) in monitors.iter().enumerate() {
            let width = (m.width.clamp(200, 8192)) & !1;
            let height = m.height.clamp(200, 8192);
            let scale_percent = m.scale_percent.clamp(100, 500);
            out.push(Self {
                left: m.left.saturating_sub(origin_x),
                top: m.top.saturating_sub(origin_y),
                width,
                height,
                scale_percent,
                primary: idx == primary_idx,
            });
        }
        Ok(out)
    }
}

pub(crate) fn push_u16_le(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

pub(crate) fn push_u32_le(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

pub(crate) fn push_i32_le(v: &mut Vec<u8>, x: i32) {
    v.extend_from_slice(&x.to_le_bytes());
}

pub(crate) fn push_u16_be(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}

pub(crate) fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

pub(crate) fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

pub(crate) fn read_u16_be(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([b[off], b[off + 1]])
}

fn push_ber_len(v: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        v.push(len as u8);
    } else if len <= 0xFF {
        v.push(0x81);
        v.push(len as u8);
    } else {
        v.push(0x82);
        push_u16_be(v, len as u16);
    }
}

fn push_ber_int(v: &mut Vec<u8>, val: u32) {
    v.push(0x02);
    if val <= 0x7F {
        v.push(1);
        v.push(val as u8);
    } else if val <= 0x7FFF {
        v.push(2);
        push_u16_be(v, val as u16);
    } else {
        v.push(3);
        v.push(((val >> 16) & 0xFF) as u8);
        v.push(((val >> 8) & 0xFF) as u8);
        v.push((val & 0xFF) as u8);
    }
}

fn encode_domain_params(
    max_channels: u32,
    max_users: u32,
    max_tokens: u32,
    max_pdu: u32,
) -> Vec<u8> {
    let mut inner = Vec::new();
    push_ber_int(&mut inner, max_channels);
    push_ber_int(&mut inner, max_users);
    push_ber_int(&mut inner, max_tokens);
    push_ber_int(&mut inner, 1); // numPriorities
    push_ber_int(&mut inner, 0); // minThroughput
    push_ber_int(&mut inner, 1); // maxHeight
    push_ber_int(&mut inner, max_pdu);
    push_ber_int(&mut inner, 2); // protocolVersion
    let mut seq = vec![0x30];
    push_ber_len(&mut seq, inner.len());
    seq.extend_from_slice(&inner);
    seq
}

fn push_per_len(v: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        v.push(len as u8);
    } else {
        v.push(0x80 | ((len >> 8) as u8));
        v.push((len & 0xFF) as u8);
    }
}

pub(crate) fn wrap_tpkt(payload: &[u8]) -> Vec<u8> {
    let total = 4 + payload.len();
    let mut out = Vec::with_capacity(total);
    out.push(0x03);
    out.push(0x00);
    push_u16_be(&mut out, total as u16);
    out.extend_from_slice(payload);
    out
}

pub(crate) fn wrap_x224_data(payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(3 + payload.len());
    body.extend_from_slice(&[0x02, 0xF0, 0x80]);
    body.extend_from_slice(payload);
    wrap_tpkt(&body)
}

pub(crate) fn build_x224_connection_request(requested_protocols: u32) -> Vec<u8> {
    let cookie = b"Cookie: mstshash=anyremote\r\n";
    let mut neg = Vec::with_capacity(8);
    neg.push(0x01); // TYPE_RDP_NEG_REQ
    neg.push(0x00);
    push_u16_le(&mut neg, 8);
    push_u32_le(&mut neg, requested_protocols);

    let x224_len = 6 + cookie.len() + neg.len();
    let mut x224 = Vec::with_capacity(1 + x224_len);
    x224.push(x224_len as u8);
    x224.push(0xE0); // CR
    x224.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00]);
    x224.extend_from_slice(cookie);
    x224.extend_from_slice(&neg);
    wrap_tpkt(&x224)
}

/// Parse an X.224 Connection Confirm body and return the negotiated protocol bitmask.
pub(crate) fn parse_x224_connection_confirm(cc: &[u8]) -> io::Result<u32> {
    if cc.len() < 7 || cc[1] != 0xD0 {
        return Err(io::Error::other(format!(
            "unexpected X.224 CC response ({} bytes)",
            cc.len()
        )));
    }
    if cc.len() >= 15 {
        let neg_type = cc[7];
        if neg_type == 0x02 {
            return Ok(read_u32_le(cc, 11));
        }
        if neg_type == 0x03 {
            let code = read_u32_le(cc, 11);
            return Err(io::Error::other(format!(
                "RDP 协议协商失败（RDP_NEG_FAILURE=0x{code:08X}）"
            )));
        }
    }
    Ok(0)
}

pub(crate) fn build_mcs_connect_initial(
    width: u16,
    height: u16,
    scale_percent: u32,
    selected_protocol: u32,
) -> Vec<u8> {
    // CS_CORE (0xC001)
    let mut cs_core = Vec::with_capacity(234);
    push_u16_le(&mut cs_core, 0xC001);
    push_u16_le(&mut cs_core, 0); // patched below
    push_u32_le(&mut cs_core, 0x0008_0004); // RDP 5.0-8.1+
    push_u16_le(&mut cs_core, width & !1);
    push_u16_le(&mut cs_core, height);
    push_u16_le(&mut cs_core, 0xCA01); // colorDepth
    push_u16_le(&mut cs_core, 0xAA03); // SASSequence
    push_u32_le(&mut cs_core, 0x0000_0409); // keyboardLayout
    push_u32_le(&mut cs_core, 26100); // clientBuild

    let mut name_buf = [0u8; 32];
    for (i, u) in "ANYREMOTE-LOOP".encode_utf16().take(15).enumerate() {
        let b = u.to_le_bytes();
        name_buf[i * 2] = b[0];
        name_buf[i * 2 + 1] = b[1];
    }
    cs_core.extend_from_slice(&name_buf);
    push_u32_le(&mut cs_core, 4); // keyboardType
    push_u32_le(&mut cs_core, 0); // keyboardSubType
    push_u32_le(&mut cs_core, 12); // keyboardFunctionKey
    cs_core.extend_from_slice(&[0u8; 64]); // imeFileName
    push_u16_le(&mut cs_core, 0xCA01); // postBeta2ColorDepth
    push_u16_le(&mut cs_core, 1); // clientProductId
    push_u32_le(&mut cs_core, 0); // serialNumber
    push_u16_le(&mut cs_core, 24); // highColorDepth
    push_u16_le(&mut cs_core, 0x000F); // supportedColorDepths
    // ERRINFO(0x1) | WANT_32BPP(0x2) | STATUSINFO(0x4) | VALID_CONN_TYPE(0x20)
    // | MONITOR_LAYOUT(0x40) | DYNVC_GFX(0x100) | HEARTBEAT(0x400)
    push_u16_le(&mut cs_core, 0x0567);
    cs_core.extend_from_slice(&[0u8; 64]); // clientDigProductId
    cs_core.push(0x06); // CONNECTION_TYPE_LAN
    cs_core.push(0x00); // pad1octet
    push_u32_le(&mut cs_core, selected_protocol);
    push_u32_le(&mut cs_core, 0); // desktopPhysicalWidth
    push_u32_le(&mut cs_core, 0); // desktopPhysicalHeight
    push_u16_le(&mut cs_core, 0); // desktopOrientation
    push_u32_le(&mut cs_core, scale_percent.clamp(100, 500)); // desktopScaleFactor
    push_u32_le(&mut cs_core, 100); // deviceScaleFactor
    let core_len = cs_core.len() as u16;
    cs_core[2..4].copy_from_slice(&core_len.to_le_bytes());

    // CS_SECURITY (0xC002)
    let mut cs_sec = Vec::with_capacity(12);
    push_u16_le(&mut cs_sec, 0xC002);
    push_u16_le(&mut cs_sec, 12);
    push_u32_le(&mut cs_sec, 0);
    push_u32_le(&mut cs_sec, 0);

    // CS_CLUSTER (0xC004)
    let mut cs_cluster = Vec::with_capacity(12);
    push_u16_le(&mut cs_cluster, 0xC004);
    push_u16_le(&mut cs_cluster, 12);
    push_u32_le(&mut cs_cluster, 0x0000_0001); // REDIRECTION_SUPPORTED
    push_u32_le(&mut cs_cluster, 0);

    // CS_NET (0xC003) - static virtual channels: "drdynvc" + "rdpsnd" + "rdpdr".
    // Windows `rdpdr.sys` (`DrSession::Connect`) opens the session audio channel
    // (`AUDIO_PLAYBACK_DVC`/`rdpsnd`) and immediately writes `PAKID_CORE_SERVER_ANNOUNCE`
    // on `"rdpdr"`. Without `"rdpdr"`, `DrSession::Connect` aborts and closes the
    // session audio handle, forcing `rdpendp.dll` into a 5-second (`50 * Sleep(100)`)
    // retry stall on every cold `IAudioClient::Initialize()`.
    let mut cs_net = Vec::with_capacity(44);
    push_u16_le(&mut cs_net, 0xC003);
    push_u16_le(&mut cs_net, 44);
    push_u32_le(&mut cs_net, 3);
    cs_net.extend_from_slice(b"drdynvc\0");
    push_u32_le(&mut cs_net, 0x8000_0000); // CHANNEL_OPTION_INITIALIZED
    cs_net.extend_from_slice(b"rdpsnd\0\0");
    push_u32_le(&mut cs_net, 0xC000_0000); // CHANNEL_OPTION_INITIALIZED | CHANNEL_OPTION_ENCRYPT_RDP
    cs_net.extend_from_slice(b"rdpdr\0\0\0");
    push_u32_le(&mut cs_net, 0x8000_0000); // CHANNEL_OPTION_INITIALIZED

    let mut gcc_blocks = Vec::new();
    gcc_blocks.extend_from_slice(&cs_core);
    gcc_blocks.extend_from_slice(&cs_sec);
    gcc_blocks.extend_from_slice(&cs_cluster);
    gcc_blocks.extend_from_slice(&cs_net);

    let mut gcc_body = Vec::new();
    gcc_body.extend_from_slice(&[
        0x00, 0x08, 0x00, 0x10, 0x00, 0x01, 0xC0, 0x00, 0x44, 0x75, 0x63, 0x61,
    ]);
    push_per_len(&mut gcc_body, gcc_blocks.len());
    gcc_body.extend_from_slice(&gcc_blocks);

    let mut t124 = vec![0x00, 0x05, 0x00, 0x14, 0x7C, 0x00, 0x01];
    push_per_len(&mut t124, gcc_body.len());
    t124.extend_from_slice(&gcc_body);

    let mut mcs_inner = Vec::new();
    mcs_inner.extend_from_slice(&[0x04, 0x01, 0x01]);
    mcs_inner.extend_from_slice(&[0x04, 0x01, 0x01]);
    mcs_inner.extend_from_slice(&[0x01, 0x01, 0xFF]);
    mcs_inner.extend_from_slice(&encode_domain_params(34, 2, 0, 65535));
    mcs_inner.extend_from_slice(&encode_domain_params(1, 1, 1, 1056));
    mcs_inner.extend_from_slice(&encode_domain_params(65535, 64535, 65535, 65535));
    mcs_inner.push(0x04); // OCTET STRING userData
    push_ber_len(&mut mcs_inner, t124.len());
    mcs_inner.extend_from_slice(&t124);

    let mut mcs = vec![0x7F, 0x65]; // APPLICATION 101
    push_ber_len(&mut mcs, mcs_inner.len());
    mcs.extend_from_slice(&mcs_inner);
    wrap_x224_data(&mcs)
}

pub(crate) fn parse_sc_net(mcs_resp: &[u8]) -> io::Result<McsChannels> {
    let marker = b"McDn";
    let pos = mcs_resp
        .windows(4)
        .position(|w| w == marker)
        .ok_or_else(|| io::Error::other("McDn marker not found in MCS Connect-Response"))?;
    let mut off = pos + 4;
    if off >= mcs_resp.len() {
        return Err(io::Error::other("truncated McDn block"));
    }
    if mcs_resp[off] & 0x80 != 0 {
        off += 2;
    } else {
        off += 1;
    }

    let mut global = 1003u16;
    let mut drdynvc = None;
    let mut rdpsnd = None;
    let mut rdpdr = None;
    while off + 4 <= mcs_resp.len() {
        let btype = read_u16_le(mcs_resp, off);
        let blen = read_u16_le(mcs_resp, off + 2) as usize;
        if blen < 4 || off + blen > mcs_resp.len() {
            break;
        }
        if btype == 0x0C03 && blen >= 8 {
            global = read_u16_le(mcs_resp, off + 4);
            let count = read_u16_le(mcs_resp, off + 6) as usize;
            if count >= 1 && off + 10 <= mcs_resp.len() {
                drdynvc = Some(read_u16_le(mcs_resp, off + 8));
            }
            if count >= 2 && off + 12 <= mcs_resp.len() {
                rdpsnd = Some(read_u16_le(mcs_resp, off + 10));
            }
            if count >= 3 && off + 14 <= mcs_resp.len() {
                rdpdr = Some(read_u16_le(mcs_resp, off + 12));
            }
        }
        off += blen;
    }
    Ok(McsChannels {
        global,
        drdynvc,
        rdpsnd,
        rdpdr,
    })
}

pub(crate) fn encode_mcs_send_data(user_id: u16, channel_id: u16, payload: &[u8]) -> Vec<u8> {
    let mut mcs = Vec::with_capacity(8 + payload.len());
    mcs.push(0x64); // SendDataRequest
    push_u16_be(&mut mcs, user_id - 1001);
    push_u16_be(&mut mcs, channel_id);
    mcs.push(0x70); // priority=1, begin|end
    push_per_len(&mut mcs, payload.len());
    mcs.extend_from_slice(payload);
    wrap_x224_data(&mcs)
}

/// Build an NLA `TS_INFO_PACKET` with `INFO_AUTOLOGON` and empty credential
/// strings (authentication and delegation already completed inside CredSSP).
/// When `allow_audio_capture` is true, sets `INFO_AUDIOCAPTURE` (`0x0020_0000`)
/// so Windows opens the native `[MS-RDPEAI]` `AUDIO_INPUT` dynamic virtual channel.
pub(crate) fn build_client_info_pdu(allow_audio_capture: bool) -> Vec<u8> {
    let mut addr_b = Vec::with_capacity(18);
    for u in "127.0.0.1".encode_utf16() {
        addr_b.extend_from_slice(&u.to_le_bytes());
    }

    let mut pkt = Vec::with_capacity(280);
    // Basic security header (SEC_INFO_PKT = 0x0040)
    push_u16_le(&mut pkt, 0x0040);
    push_u16_le(&mut pkt, 0x0000);

    // TS_INFO_PACKET
    push_u32_le(&mut pkt, 0); // CodePage
    // INFO_MOUSE(0x1) | INFO_DISABLECTRLALTDEL(0x2) | INFO_AUTOLOGON(0x8) | INFO_UNICODE(0x10)
    // | INFO_MAXIMIZESHELL(0x20) | INFO_LOGONNOTIFY(0x40) | INFO_ENABLEWINDOWSKEY(0x100)
    // | INFO_LOGONERRORS(0x10000) [| INFO_AUDIOCAPTURE(0x200000)]
    // Intentionally omit INFO_NOAUDIOPLAYBACK (0x80000) and INFO_REMOTECONSOLEAUDIO (0x2000)
    // so Windows exposes an active silent "Remote Audio" endpoint routed to our `rdpsnd` sink
    // instead of disabling session audio or playing out loud on the workstation speakers.
    let mut flags = 0x0001_017Bu32;
    if allow_audio_capture {
        flags |= 0x0020_0000;
    }
    push_u32_le(&mut pkt, flags);
    push_u16_le(&mut pkt, 0); // cbDomain (delegated via CredSSP)
    push_u16_le(&mut pkt, 0); // cbUserName (delegated via CredSSP)
    push_u16_le(&mut pkt, 0); // cbPassword (delegated via CredSSP)
    push_u16_le(&mut pkt, 0); // cbAlternateShell
    push_u16_le(&mut pkt, 0); // cbWorkingDir

    pkt.extend_from_slice(&[0, 0]); // domain NUL
    pkt.extend_from_slice(&[0, 0]); // user NUL
    pkt.extend_from_slice(&[0, 0]); // password NUL
    pkt.extend_from_slice(&[0, 0]); // shell NUL
    pkt.extend_from_slice(&[0, 0]); // workdir NUL

    // TS_EXTENDED_INFO_PACKET
    push_u16_le(&mut pkt, 0x0002); // AF_INET
    push_u16_le(&mut pkt, (addr_b.len() + 2) as u16);
    pkt.extend_from_slice(&addr_b);
    pkt.extend_from_slice(&[0, 0]);
    push_u16_le(&mut pkt, 2); // cbClientDir (NUL only)
    pkt.extend_from_slice(&[0, 0]);
    pkt.extend_from_slice(&[0u8; 172]); // clientTimeZone
    push_u32_le(&mut pkt, 0); // clientSessionId
    push_u32_le(&mut pkt, 0x0000_0080); // PERF_ENABLE_FONT_SMOOTHING
    pkt
}

fn push_cap(caps: &mut Vec<u8>, cap_type: u16, body: &[u8]) {
    push_u16_le(caps, cap_type);
    push_u16_le(caps, (4 + body.len()) as u16);
    caps.extend_from_slice(body);
}

pub(crate) fn build_confirm_active_pdu(
    user_id: u16,
    share_id: u32,
    width: u16,
    height: u16,
) -> Vec<u8> {
    let mut caps = Vec::new();
    let mut cap_count = 0u16;

    // 1. CAPSTYPE_GENERAL (1)
    {
        let mut b = Vec::new();
        push_u16_le(&mut b, 1); // OSMAJOR_WINDOWS
        push_u16_le(&mut b, 3); // OSMINOR_WINDOWS_NT
        push_u16_le(&mut b, 0x0200);
        push_u16_le(&mut b, 0);
        push_u16_le(&mut b, 0);
        // FASTPATH_OUTPUT(0x1) | LONG_CRED(0x4) | AUTORECONNECT(0x8) | NO_BITMAP_COMP_HDR(0x400)
        push_u16_le(&mut b, 0x040D);
        push_u16_le(&mut b, 0);
        push_u16_le(&mut b, 0);
        push_u16_le(&mut b, 0);
        b.push(1); // refreshRectSupport
        b.push(1); // suppressOutputSupport
        push_cap(&mut caps, 1, &b);
        cap_count += 1;
    }

    // 2. CAPSTYPE_BITMAP (2)
    {
        let mut b = Vec::new();
        push_u16_le(&mut b, 32);
        push_u16_le(&mut b, 1);
        push_u16_le(&mut b, 1);
        push_u16_le(&mut b, 1);
        push_u16_le(&mut b, width & !1);
        push_u16_le(&mut b, height);
        push_u16_le(&mut b, 0);
        push_u16_le(&mut b, 1); // desktopResizeFlag
        push_u16_le(&mut b, 1); // bitmapCompressionFlag
        b.push(0);
        b.push(0x0E);
        push_u16_le(&mut b, 1); // multipleRectangleSupport
        push_u16_le(&mut b, 0);
        push_cap(&mut caps, 2, &b);
        cap_count += 1;
    }

    // 3. CAPSTYPE_ORDER (3)
    {
        let mut b = vec![0u8; 84];
        b[20..22].copy_from_slice(&1u16.to_le_bytes());
        b[22..24].copy_from_slice(&20u16.to_le_bytes());
        b[26..28].copy_from_slice(&1u16.to_le_bytes());
        b[30..32].copy_from_slice(&0x000Au16.to_le_bytes());
        b[68..72].copy_from_slice(&230_400u32.to_le_bytes());
        push_cap(&mut caps, 3, &b);
        cap_count += 1;
    }

    // 4. CAPSTYPE_BITMAPCACHE (4)
    push_cap(&mut caps, 4, &[0u8; 36]);
    cap_count += 1;

    // 5. CAPSTYPE_CONTROL (5)
    {
        let mut b = Vec::new();
        push_u16_le(&mut b, 0);
        push_u16_le(&mut b, 0);
        push_u16_le(&mut b, 2);
        push_u16_le(&mut b, 2);
        push_cap(&mut caps, 5, &b);
        cap_count += 1;
    }

    // 6. CAPSTYPE_ACTIVATION (7)
    push_cap(&mut caps, 7, &[0u8; 8]);
    cap_count += 1;

    // 7. CAPSTYPE_POINTER (8)
    {
        let mut b = Vec::new();
        push_u16_le(&mut b, 1);
        push_u16_le(&mut b, 20);
        push_u16_le(&mut b, 20);
        push_cap(&mut caps, 8, &b);
        cap_count += 1;
    }

    // 8. CAPSTYPE_SHARE (9)
    push_cap(&mut caps, 9, &[0u8; 4]);
    cap_count += 1;

    // 9. CAPSTYPE_COLORCACHE (10)
    {
        let mut b = Vec::new();
        push_u16_le(&mut b, 6);
        push_u16_le(&mut b, 0);
        push_cap(&mut caps, 10, &b);
        cap_count += 1;
    }

    // 10. CAPSTYPE_SOUND (12)
    push_cap(&mut caps, 12, &[0u8; 4]);
    cap_count += 1;

    // 11. CAPSTYPE_INPUT (13)
    {
        let mut b = vec![0u8; 84];
        b[0..2].copy_from_slice(&0x0035u16.to_le_bytes());
        b[4..8].copy_from_slice(&0x0000_0409u32.to_le_bytes());
        b[8..12].copy_from_slice(&4u32.to_le_bytes());
        b[16..20].copy_from_slice(&12u32.to_le_bytes());
        push_cap(&mut caps, 13, &b);
        cap_count += 1;
    }

    // 12. CAPSTYPE_FONT (14)
    {
        let mut b = Vec::new();
        push_u16_le(&mut b, 1);
        push_u16_le(&mut b, 0);
        push_cap(&mut caps, 14, &b);
        cap_count += 1;
    }

    // 13. CAPSTYPE_VIRTUALCHANNEL (20)
    {
        let mut b = Vec::new();
        push_u32_le(&mut b, 0);
        push_u32_le(&mut b, 1600);
        push_cap(&mut caps, 20, &b);
        cap_count += 1;
    }

    // 14. CAPSTYPE_MULTIFRAGMENTUPDATE (26)
    {
        let mut b = Vec::new();
        push_u32_le(&mut b, 38_055);
        push_cap(&mut caps, 26, &b);
        cap_count += 1;
    }

    // 15. CAPSTYPE_SURFACE_COMMANDS (28)
    push_cap(&mut caps, 28, &[0u8; 8]);
    cap_count += 1;

    // 16. CAPSTYPE_BITMAP_CODECS (29)
    push_cap(&mut caps, 29, &[0u8]);
    cap_count += 1;

    let source_desc = b"MSTSC\0";
    let combined_len = (4 + caps.len()) as u16;

    let mut pdu = Vec::new();
    push_u16_le(&mut pdu, 0); // patched below
    push_u16_le(&mut pdu, 0x0013); // PDUTYPE_CONFIRMACTIVEPDU | v1
    push_u16_le(&mut pdu, user_id);
    push_u32_le(&mut pdu, share_id);
    push_u16_le(&mut pdu, 0x03EA); // originatorId
    push_u16_le(&mut pdu, source_desc.len() as u16);
    push_u16_le(&mut pdu, combined_len);
    pdu.extend_from_slice(source_desc);
    push_u16_le(&mut pdu, cap_count);
    push_u16_le(&mut pdu, 0);
    pdu.extend_from_slice(&caps);

    let total = pdu.len() as u16;
    pdu[0..2].copy_from_slice(&total.to_le_bytes());
    pdu
}

fn build_share_data_pdu(user_id: u16, share_id: u32, pdu_type2: u8, body: &[u8]) -> Vec<u8> {
    let total = 6 + 12 + body.len();
    let mut pdu = Vec::with_capacity(total);
    push_u16_le(&mut pdu, total as u16);
    push_u16_le(&mut pdu, 0x0017); // PDUTYPE_DATAPDU | v1
    push_u16_le(&mut pdu, user_id);
    push_u32_le(&mut pdu, share_id);
    pdu.push(0); // pad1
    pdu.push(1); // STREAM_LOW
    push_u16_le(&mut pdu, (4 + body.len()) as u16);
    pdu.push(pdu_type2);
    pdu.push(0);
    push_u16_le(&mut pdu, 0);
    pdu.extend_from_slice(body);
    pdu
}

pub(crate) fn build_sync_pdu(user_id: u16, share_id: u32) -> Vec<u8> {
    let mut b = Vec::new();
    push_u16_le(&mut b, 1); // SYNCMSGTYPE_SYNC
    push_u16_le(&mut b, user_id);
    build_share_data_pdu(user_id, share_id, 31, &b)
}

pub(crate) fn build_control_pdu(user_id: u16, share_id: u32, action: u16) -> Vec<u8> {
    let mut b = Vec::new();
    push_u16_le(&mut b, action);
    push_u16_le(&mut b, 0);
    push_u32_le(&mut b, 0);
    build_share_data_pdu(user_id, share_id, 20, &b)
}

pub(crate) fn build_font_list_pdu(user_id: u16, share_id: u32) -> Vec<u8> {
    let mut b = Vec::new();
    push_u16_le(&mut b, 0);
    push_u16_le(&mut b, 0);
    push_u16_le(&mut b, 0x0003); // FONTLIST_FIRST | FONTLIST_LAST
    push_u16_le(&mut b, 0x0032);
    build_share_data_pdu(user_id, share_id, 39, &b)
}

pub(crate) fn wrap_static_vc(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    push_u32_le(&mut out, payload.len() as u32);
    push_u32_le(&mut out, 0x0000_0003); // CHANNEL_FLAG_FIRST | CHANNEL_FLAG_LAST
    out.extend_from_slice(payload);
    out
}

fn encode_dvc_id(out: &mut Vec<u8>, id: u32) -> u8 {
    if id <= 0xFF {
        out.push(id as u8);
        0
    } else if id <= 0xFFFF {
        push_u16_le(out, id as u16);
        1
    } else {
        push_u32_le(out, id);
        2
    }
}

fn encode_dvc_len(out: &mut Vec<u8>, len: usize) -> u8 {
    if len <= 0xFF {
        out.push(len as u8);
        0
    } else if len <= 0xFFFF {
        push_u16_le(out, len as u16);
        1
    } else {
        push_u32_le(out, len as u32);
        2
    }
}

/// Encode one or more static-channel `drdynvc` DATA/DATA_FIRST packets for `payload`.
pub(crate) fn build_dvc_data_packets(dvc_channel_id: u32, payload: &[u8]) -> Vec<Vec<u8>> {
    let mut id_bytes = Vec::new();
    let cb_id = encode_dvc_id(&mut id_bytes, dvc_channel_id);

    if payload.len() <= DYNVC_MAX_DATA_CHUNK {
        let mut dvc = Vec::with_capacity(1 + id_bytes.len() + payload.len());
        dvc.push((0x03 << 4) | cb_id); // DYNVC_DATA
        dvc.extend_from_slice(&id_bytes);
        dvc.extend_from_slice(payload);
        return vec![wrap_static_vc(&dvc)];
    }

    let mut packets = Vec::new();
    for (idx, chunk) in payload.chunks(DYNVC_MAX_DATA_CHUNK).enumerate() {
        let mut dvc = Vec::with_capacity(6 + id_bytes.len() + chunk.len());
        if idx == 0 {
            let mut len_bytes = Vec::new();
            let sp = encode_dvc_len(&mut len_bytes, payload.len());
            dvc.push((0x02 << 4) | (sp << 2) | cb_id); // DYNVC_DATA_FIRST
            dvc.extend_from_slice(&id_bytes);
            dvc.extend_from_slice(&len_bytes);
        } else {
            dvc.push((0x03 << 4) | cb_id); // DYNVC_DATA
            dvc.extend_from_slice(&id_bytes);
        }
        dvc.extend_from_slice(chunk);
        packets.push(wrap_static_vc(&dvc));
    }
    packets
}

pub(crate) fn build_dvc_close(dvc_channel_id: u32) -> Vec<u8> {
    let mut id_bytes = Vec::new();
    let cb_id = encode_dvc_id(&mut id_bytes, dvc_channel_id);
    let mut dvc = Vec::with_capacity(1 + id_bytes.len());
    dvc.push((0x04 << 4) | cb_id); // DYNVC_CLOSE
    dvc.extend_from_slice(&id_bytes);
    wrap_static_vc(&dvc)
}

/// Build `RDPGFX_CAPS_ADVERTISE_PDU` for `Microsoft::Windows::RDS::Graphics`.
///
/// Advertising `VERSION10` + `VERSION8` with `SMALL_CACHE | AVC_DISABLED`
/// activates Windows 11's modern WDDM RDPGFX pipeline without competing with
/// AnyRemote for hardware NVENC sessions; `client.rs` acknowledges every
/// `RDPGFX_END_FRAME_PDU` immediately (`0 ms`) so `RDPUDD`/`dwm.exe` never
/// throttle WGC below 60 FPS during active motion while staying idle at 0 FPS
/// when the desktop is static.
pub(crate) fn build_rdpgfx_caps_advertise(dvc_channel_id: u32) -> Vec<u8> {
    let mut pdu = Vec::with_capacity(34);
    let total_len: u32 = 8 + 2 + 12 * 2;
    push_u16_le(&mut pdu, 0x0012); // RDPGFX_CMDID_CAPSADVERTISE
    push_u16_le(&mut pdu, 0);
    push_u32_le(&mut pdu, total_len);
    push_u16_le(&mut pdu, 2); // capsSetCount

    // RDPGFX_CAPSET_VERSION10 (0x000A0002), capsDataLength = 4, SMALL_CACHE(0x2) | AVC_DISABLED(0x20)
    push_u32_le(&mut pdu, 0x000A_0002);
    push_u32_le(&mut pdu, 4);
    push_u32_le(&mut pdu, 0x0000_0022);

    // RDPGFX_CAPSET_VERSION8 (0x00080004), capsDataLength = 4, SMALL_CACHE(0x2)
    push_u32_le(&mut pdu, 0x0008_0004);
    push_u32_le(&mut pdu, 4);
    push_u32_le(&mut pdu, 0x0000_0002);

    build_dvc_data_packets(dvc_channel_id, &pdu)
        .into_iter()
        .next()
        .expect("single caps packet")
}

/// Build `DISPLAYCONTROL_MONITOR_LAYOUT_PDU` packets wrapped in `drdynvc`.
pub(crate) fn build_display_layout_dvc(
    dvc_channel_id: u32,
    monitors: &[DisplayMonitorSpec],
) -> io::Result<Vec<Vec<u8>>> {
    let normalized = DisplayMonitorSpec::normalize_layout(monitors)?;
    let mut disp = Vec::with_capacity(16 + 40 * normalized.len());
    let total_len = 8 + 8 + 40 * normalized.len();
    push_u32_le(&mut disp, 2); // DISPLAYCONTROL_PDU_TYPE_MONITORLAYOUT
    push_u32_le(&mut disp, total_len as u32);
    push_u32_le(&mut disp, 40); // MonitorLayoutSize
    push_u32_le(&mut disp, normalized.len() as u32);

    for m in &normalized {
        push_u32_le(&mut disp, if m.primary { 1 } else { 0 });
        push_i32_le(&mut disp, m.left);
        push_i32_le(&mut disp, m.top);
        push_u32_le(&mut disp, m.width);
        push_u32_le(&mut disp, m.height);
        push_u32_le(&mut disp, 0); // PhysicalWidth
        push_u32_le(&mut disp, 0); // PhysicalHeight
        push_u32_le(&mut disp, 0); // Orientation (landscape)
        push_u32_le(&mut disp, m.scale_percent);
        push_u32_le(&mut disp, 100); // DeviceScaleFactor (100/140/180)
    }

    Ok(build_dvc_data_packets(dvc_channel_id, &disp))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ServerFrame {
    Tpkt(Vec<u8>),
    FastPath(usize),
}

/// Incrementally parse one TPKT or FastPath frame from the front of `buf`.
/// Returns `Ok(None)` if `buf` does not yet hold a complete frame.
pub(crate) fn try_parse_server_frame(buf: &[u8]) -> io::Result<Option<(ServerFrame, usize)>> {
    if buf.is_empty() {
        return Ok(None);
    }
    let b0 = buf[0];
    if b0 == 0x03 {
        if buf.len() < 4 {
            return Ok(None);
        }
        let total = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if total < 4 {
            return Err(io::Error::other(format!("invalid TPKT length {total}")));
        }
        if buf.len() < total {
            return Ok(None);
        }
        Ok(Some((ServerFrame::Tpkt(buf[4..total].to_vec()), total)))
    } else if (b0 & 0x03) == 0x00 {
        if buf.len() < 2 {
            return Ok(None);
        }
        let (total, hdr_len) = if buf[1] & 0x80 != 0 {
            if buf.len() < 3 {
                return Ok(None);
            }
            (
                (((buf[1] & 0x7F) as usize) << 8) | (buf[2] as usize),
                3usize,
            )
        } else {
            (buf[1] as usize, 2usize)
        };
        if total < hdr_len {
            return Err(io::Error::other(format!("invalid FastPath length {total}")));
        }
        if buf.len() < total {
            return Ok(None);
        }
        Ok(Some((ServerFrame::FastPath(total), total)))
    } else {
        Err(io::Error::other(format!(
            "unexpected RDP frame lead byte 0x{b0:02X}"
        )))
    }
}

pub(crate) fn parse_mcs_indication(tpkt_body: &[u8]) -> Option<(u16, &[u8])> {
    if tpkt_body.len() < 11 || tpkt_body[0] != 0x02 || tpkt_body[1] != 0xF0 {
        return None;
    }
    let mcs = &tpkt_body[3..];
    if mcs[0] != 0x68 {
        return None;
    }
    let channel_id = read_u16_be(mcs, 3);
    let mut off = 6;
    if off >= mcs.len() {
        return None;
    }
    let plen = if mcs[off] & 0x80 != 0 {
        if off + 1 >= mcs.len() {
            return None;
        }
        let n = (((mcs[off] & 0x7F) as usize) << 8) | (mcs[off + 1] as usize);
        off += 2;
        n
    } else {
        let n = mcs[off] as usize;
        off += 1;
        n
    };
    let end = (off + plen).min(mcs.len());
    Some((channel_id, &mcs[off..end]))
}

/// Decode a `drdynvc` channel ID starting at `dvc[1..]` per `cb_id = dvc[0] & 0x03`.
pub(crate) fn parse_dvc_id(dvc: &[u8]) -> Option<(usize, u32)> {
    let cb_id = dvc.first()? & 0x03;
    match cb_id {
        0 if dvc.len() >= 2 => Some((1, u32::from(dvc[1]))),
        1 if dvc.len() >= 3 => Some((2, u32::from(read_u16_le(dvc, 1)))),
        2 if dvc.len() >= 5 => Some((4, read_u32_le(dvc, 1))),
        _ => None,
    }
}

/// Decode the total-length prefix of a `DYNVC_DATA_FIRST` header (`cmd == 0x02`).
pub(crate) fn parse_dvc_first_len(hdr: u8, bytes: &[u8]) -> Option<(usize, usize)> {
    let sp = (hdr >> 2) & 0x03;
    match sp {
        0 if !bytes.is_empty() => Some((1, bytes[0] as usize)),
        1 if bytes.len() >= 2 => Some((2, read_u16_le(bytes, 0) as usize)),
        2 if bytes.len() >= 4 => Some((4, read_u32_le(bytes, 0) as usize)),
        _ => None,
    }
}

/// Silent `[MS-RDPEA]` (`rdpsnd`) static virtual-channel state machine.
///
/// Gives the headless loopback RDP session an active 48 kHz stereo PCM
/// "Remote Audio" render endpoint so browsers and desktop apps actually render
/// audio into the Windows Audio Engine (allowing AnyRemote's WASAPI
/// ProcessTree loopback to capture and forward mapped-app audio), while
/// acknowledging and discarding RDP wave chunks without touching physical
/// workstation speakers.
#[derive(Default)]
pub(crate) struct RdpSndSink {
    control_buf: Vec<u8>,
    discarding_wave2: Option<(u16, u8)>,
    expecting_legacy_wave: Option<(u16, u8)>,
    discarding_unknown: bool,
    dvc_expected_len: Option<usize>,
    dvc_received_len: usize,
}

impl RdpSndSink {
    /// Process one MCS static-VC payload on `rdpsnd` and return zero or more
    /// static-VC-wrapped replies ready for `encode_mcs_send_data`.
    pub(crate) fn handle_static_vc(&mut self, payload: &[u8]) -> Vec<Vec<u8>> {
        if payload.len() < 8 {
            return Vec::new();
        }
        let flags = read_u32_le(payload, 4);
        let chunk = &payload[8..];
        let is_first = (flags & CHANNEL_FLAG_FIRST) != 0;
        let is_last = (flags & CHANNEL_FLAG_LAST) != 0;
        self.handle_fragment(is_first, is_last, chunk)
            .into_iter()
            .map(|raw| wrap_static_vc(&raw))
            .collect()
    }

    /// Process one `AUDIO_PLAYBACK_DVC` (`drdynvc`) DATA_FIRST/DATA chunk and
    /// return zero or more raw `[MS-RDPEA]` PDUs to wrap with `build_dvc_data_packets`.
    pub(crate) fn handle_dvc_chunk(
        &mut self,
        is_first_cmd: bool,
        first_total_len: Option<usize>,
        chunk: &[u8],
    ) -> Vec<Vec<u8>> {
        if is_first_cmd {
            let total = first_total_len.unwrap_or(chunk.len());
            self.dvc_expected_len = Some(total);
            self.dvc_received_len = chunk.len();
            let is_last = self.dvc_received_len >= total;
            if is_last {
                self.dvc_expected_len = None;
                self.dvc_received_len = 0;
            }
            return self.handle_fragment(true, is_last, chunk);
        }
        if let Some(total) = self.dvc_expected_len {
            self.dvc_received_len = self.dvc_received_len.saturating_add(chunk.len());
            let is_last = self.dvc_received_len >= total;
            if is_last {
                self.dvc_expected_len = None;
                self.dvc_received_len = 0;
            }
            self.handle_fragment(false, is_last, chunk)
        } else {
            self.handle_fragment(true, true, chunk)
        }
    }

    fn handle_fragment(&mut self, is_first: bool, is_last: bool, chunk: &[u8]) -> Vec<Vec<u8>> {
        if is_first {
            self.control_buf.clear();
            self.discarding_wave2 = None;
            self.discarding_unknown = false;

            if chunk.first() == Some(&SNDC_FORMATS) {
                self.expecting_legacy_wave = None;
            }
            if let Some((ts, block_no)) = self.expecting_legacy_wave.take() {
                // Legacy SNDC_WAVE data PDU follows SNDC_WAVEINFO as raw bytes.
                self.discarding_wave2 = Some((ts, block_no));
            } else if let Some(&msg_type) = chunk.first() {
                match msg_type {
                    SNDC_WAVE2 => {
                        if chunk.len() >= 12 {
                            let ts = read_u16_le(chunk, 4);
                            let block_no = chunk[8];
                            self.discarding_wave2 = Some((ts, block_no));
                        } else {
                            self.discarding_unknown = true;
                        }
                    }
                    SNDC_WAVE => {
                        if chunk.len() >= 12 {
                            let ts = read_u16_le(chunk, 4);
                            let block_no = chunk[8];
                            self.expecting_legacy_wave = Some((ts, block_no));
                        }
                        self.discarding_unknown = true;
                    }
                    SNDC_FORMATS | SNDC_TRAINING if chunk.len() <= RDPSND_MAX_CONTROL_PDU_BYTES => {
                        self.control_buf.extend_from_slice(chunk);
                    }
                    _ => {
                        self.discarding_unknown = true;
                    }
                }
            }
        } else if !self.discarding_unknown && self.discarding_wave2.is_none() {
            if self.control_buf.len().saturating_add(chunk.len()) <= RDPSND_MAX_CONTROL_PDU_BYTES {
                self.control_buf.extend_from_slice(chunk);
            } else {
                self.control_buf.clear();
                self.discarding_unknown = true;
            }
        }

        if !is_last {
            return Vec::new();
        }

        if let Some((ts, block_no)) = self.discarding_wave2.take() {
            return vec![build_rdpsnd_wave_confirm(ts, block_no)];
        }
        if self.discarding_unknown {
            self.discarding_unknown = false;
            return Vec::new();
        }

        let pdu = std::mem::take(&mut self.control_buf);
        self.handle_control_pdu(&pdu)
    }

    fn handle_control_pdu(&mut self, pdu: &[u8]) -> Vec<Vec<u8>> {
        if pdu.len() < 4 {
            return Vec::new();
        }
        match pdu[0] {
            SNDC_FORMATS => build_rdpsnd_formats_replies(pdu),
            SNDC_TRAINING if pdu.len() >= 8 => {
                let ts = read_u16_le(pdu, 4);
                let pack_size = read_u16_le(pdu, 6);
                vec![build_rdpsnd_training_confirm(ts, pack_size)]
            }
            _ => Vec::new(),
        }
    }
}

fn build_rdpsnd_wave_confirm(timestamp: u16, block_no: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.push(SNDC_WAVECONFIRM);
    out.push(0);
    push_u16_le(&mut out, 4);
    push_u16_le(&mut out, timestamp);
    out.push(block_no);
    out.push(0);
    out
}

fn build_rdpsnd_training_confirm(timestamp: u16, pack_size: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.push(SNDC_TRAINING);
    out.push(0);
    push_u16_le(&mut out, 4);
    push_u16_le(&mut out, timestamp);
    push_u16_le(&mut out, pack_size);
    out
}

fn build_rdpsnd_quality_mode(mode: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.push(SNDC_QUALITYMODE);
    out.push(0);
    push_u16_le(&mut out, 4);
    push_u16_le(&mut out, mode);
    push_u16_le(&mut out, 0);
    out
}

fn default_pcm_48k_stereo_format() -> Vec<u8> {
    let mut fmt = Vec::with_capacity(18);
    push_u16_le(&mut fmt, WAVE_FORMAT_PCM); // wFormatTag
    push_u16_le(&mut fmt, 2); // nChannels
    push_u32_le(&mut fmt, 48_000); // nSamplesPerSec
    push_u32_le(&mut fmt, 48_000 * 4); // nAvgBytesPerSec
    push_u16_le(&mut fmt, 4); // nBlockAlign
    push_u16_le(&mut fmt, 16); // wBitsPerSample
    push_u16_le(&mut fmt, 0); // cbSize
    fmt
}

fn build_rdpsnd_formats_replies(server_pdu: &[u8]) -> Vec<Vec<u8>> {
    // 4-byte header + 20-byte fixed SERVER_AUDIO_VERSION_AND_FORMATS body.
    if server_pdu.len() < 24 {
        return Vec::new();
    }
    let num_formats = read_u16_le(server_pdu, 18) as usize;
    let server_version = read_u16_le(server_pdu, 21);

    let mut off = 24usize;
    let mut preferred_48k: Option<Vec<u8>> = None;
    let mut fallback_pcm: Vec<Vec<u8>> = Vec::new();
    for _ in 0..num_formats {
        if off + 18 > server_pdu.len() {
            break;
        }
        let tag = read_u16_le(server_pdu, off);
        let channels = read_u16_le(server_pdu, off + 2);
        let sample_rate = read_u32_le(server_pdu, off + 4);
        let bits = read_u16_le(server_pdu, off + 14);
        let cb_size = read_u16_le(server_pdu, off + 16) as usize;
        let entry_len = 18usize.saturating_add(cb_size);
        if off.saturating_add(entry_len) > server_pdu.len() {
            break;
        }
        if tag == WAVE_FORMAT_PCM && cb_size == 0 {
            let entry = server_pdu[off..off + entry_len].to_vec();
            if channels == 2 && sample_rate == 48_000 && bits == 16 && preferred_48k.is_none() {
                preferred_48k = Some(entry);
            } else if fallback_pcm.len() < 4 {
                fallback_pcm.push(entry);
            }
        }
        off += entry_len;
    }

    let selected: Vec<Vec<u8>> = if let Some(exact) = preferred_48k {
        vec![exact]
    } else if !fallback_pcm.is_empty() {
        fallback_pcm
    } else {
        vec![default_pcm_48k_stereo_format()]
    };

    let negotiated_version = server_version.min(8);
    let formats_bytes: usize = selected.iter().map(Vec::len).sum();
    let body_size = (20 + formats_bytes) as u16;
    let mut reply = Vec::with_capacity(4 + body_size as usize);
    reply.push(SNDC_FORMATS);
    reply.push(0);
    push_u16_le(&mut reply, body_size);
    push_u32_le(&mut reply, 0x0000_0001); // TSSNDCAPS_ALIVE
    push_u32_le(&mut reply, 0xFFFF_FFFF); // dwVolume (full stereo)
    push_u32_le(&mut reply, 0); // dwPitch
    push_u16_le(&mut reply, 0); // wDGramPort
    push_u16_le(&mut reply, selected.len() as u16);
    reply.push(0); // cLastBlockConfirmed
    push_u16_le(&mut reply, negotiated_version);
    reply.push(0); // bPad
    for fmt in &selected {
        reply.extend_from_slice(fmt);
    }

    let mut out = vec![reply];
    if negotiated_version >= 6 {
        // HIGH_QUALITY (0x0002) keeps the negotiated 48 kHz stereo PCM format active.
        out.push(build_rdpsnd_quality_mode(0x0002));
    }
    out
}

/// Minimal zero-device `[MS-RDPEFS]` (`rdpdr`) static virtual-channel responder.
///
/// Completes `rdpdr.sys`'s core handshake with zero redirected drives,
/// printers, or ports so `DrSession::Connect` retains the session's
/// `AUDIO_PLAYBACK_DVC` handle for `rdpendp.dll` and cold `Remote Audio`
/// initialization completes in milliseconds instead of stalling 5 seconds.
#[derive(Default)]
pub(crate) struct RdpDrSink {
    buf: Vec<u8>,
    discarding: bool,
    minor_version: u16,
}

impl RdpDrSink {
    /// Process one MCS static-VC payload on `rdpdr` and return zero or more
    /// static-VC-wrapped replies ready for `encode_mcs_send_data`.
    pub(crate) fn handle_static_vc(&mut self, payload: &[u8]) -> Vec<Vec<u8>> {
        if payload.len() < 8 {
            return Vec::new();
        }
        let flags = read_u32_le(payload, 4);
        let chunk = &payload[8..];
        let is_first = (flags & CHANNEL_FLAG_FIRST) != 0;
        let is_last = (flags & CHANNEL_FLAG_LAST) != 0;

        if is_first {
            self.buf.clear();
            self.discarding = false;
        }
        if !self.discarding {
            if self.buf.len().saturating_add(chunk.len()) <= RDPDR_MAX_CONTROL_PDU_BYTES {
                self.buf.extend_from_slice(chunk);
            } else {
                self.buf.clear();
                self.discarding = true;
            }
        }
        if !is_last {
            return Vec::new();
        }
        if self.discarding {
            self.discarding = false;
            return Vec::new();
        }

        let pdu = std::mem::take(&mut self.buf);
        self.handle_pdu(&pdu)
            .into_iter()
            .map(|raw| wrap_static_vc(&raw))
            .collect()
    }

    fn handle_pdu(&mut self, pdu: &[u8]) -> Vec<Vec<u8>> {
        if pdu.len() < 4 {
            return Vec::new();
        }
        let component = read_u16_le(pdu, 0);
        let packet_id = read_u16_le(pdu, 2);
        if component != RDPDR_CTYP_CORE {
            return Vec::new();
        }

        match packet_id {
            PAKID_CORE_SERVER_ANNOUNCE if pdu.len() >= 12 => {
                let server_minor = read_u16_le(pdu, 6);
                let client_id = read_u32_le(pdu, 8);
                let minor = server_minor.clamp(0x0002, 0x000D);
                self.minor_version = minor;
                vec![
                    build_rdpdr_client_announce_reply(minor, client_id),
                    build_rdpdr_client_name_request("ANYREMOTE-LOOP"),
                ]
            }
            PAKID_CORE_SERVER_CAPABILITY => {
                let minor = if self.minor_version != 0 {
                    self.minor_version
                } else {
                    0x000D
                };
                vec![build_rdpdr_client_capability_response(minor)]
            }
            PAKID_CORE_CLIENTID_CONFIRM => vec![build_rdpdr_empty_device_list()],
            _ => Vec::new(),
        }
    }
}

fn build_rdpdr_client_announce_reply(minor_version: u16, client_id: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    push_u16_le(&mut out, RDPDR_CTYP_CORE);
    push_u16_le(&mut out, PAKID_CORE_CLIENTID_CONFIRM);
    push_u16_le(&mut out, 1); // VersionMajor
    push_u16_le(&mut out, minor_version);
    push_u32_le(&mut out, client_id);
    out
}

fn build_rdpdr_client_name_request(name: &str) -> Vec<u8> {
    let mut utf16: Vec<u8> = Vec::with_capacity((name.len() + 1) * 2);
    for unit in name.encode_utf16().chain(Some(0)) {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = Vec::with_capacity(16 + utf16.len());
    push_u16_le(&mut out, RDPDR_CTYP_CORE);
    push_u16_le(&mut out, PAKID_CORE_CLIENT_NAME);
    push_u32_le(&mut out, 1); // UnicodeFlag = TRUE
    push_u32_le(&mut out, 0); // CodePage
    push_u32_le(&mut out, utf16.len() as u32);
    out.extend_from_slice(&utf16);
    out
}

fn build_rdpdr_client_capability_response(minor_version: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(52);
    push_u16_le(&mut out, RDPDR_CTYP_CORE);
    push_u16_le(&mut out, PAKID_CORE_CLIENT_CAPABILITY);
    push_u16_le(&mut out, 1); // numCapabilities
    push_u16_le(&mut out, 0); // Padding

    // CAP_GENERAL_TYPE (0x0001), CapabilityLength = 44, GENERAL_CAPABILITY_VERSION_02 (2)
    push_u16_le(&mut out, 0x0001);
    push_u16_le(&mut out, 44);
    push_u32_le(&mut out, 0x0000_0002);
    push_u32_le(&mut out, 2); // osType (OS_TYPE_WINNT)
    push_u32_le(&mut out, 0); // osVersion
    push_u16_le(&mut out, 1); // protocolMajorVersion
    push_u16_le(&mut out, minor_version);
    push_u32_le(&mut out, 0); // ioCode1
    push_u32_le(&mut out, 0); // ioCode2
    push_u32_le(&mut out, 0); // extendedPDU
    push_u32_le(&mut out, 0); // extraFlags1
    push_u32_le(&mut out, 0); // extraFlags2
    push_u32_le(&mut out, 0); // SpecialTypeDeviceCap
    out
}

fn build_rdpdr_empty_device_list() -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    push_u16_le(&mut out, RDPDR_CTYP_CORE);
    push_u16_le(&mut out, PAKID_CORE_DEVICELIST_ANNOUNCE);
    push_u32_le(&mut out, 0); // DeviceCount = 0
    out
}
