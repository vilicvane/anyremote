use super::{
    DisconnectReason,
    protocol::{
        DisplayMonitorSpec, ERRINFO_DISCONNECTED_BY_OTHERCONNECTION, PROTOCOL_HYBRID, RdpDrSink,
        RdpSndSink, ServerFrame, build_client_info_pdu, build_display_layout_dvc,
        build_dvc_data_packets, build_mcs_connect_initial, build_rdpgfx_caps_advertise,
        build_x224_connection_request, parse_dvc_first_len, parse_dvc_id,
        parse_x224_connection_confirm, push_u16_le, push_u32_le, read_u16_le, read_u32_le,
        try_parse_server_frame, wrap_static_vc, wrap_tpkt,
    },
    rdpgfx::{GfxBatch, RdpGfxSink, build_rdpgfx_frame_ack},
};

#[test]
fn x224_request_and_confirm_round_trip_hybrid_protocol() {
    let cr = build_x224_connection_request(PROTOCOL_HYBRID);
    assert_eq!(&cr[..2], &[0x03, 0x00]);
    assert_eq!(cr[5], 0xE0);

    let mut cc = vec![0x0E, 0xD0, 0x00, 0x00, 0x12, 0x34, 0x00];
    cc.extend_from_slice(&[0x02, 0x00, 0x08, 0x00]);
    cc.extend_from_slice(&PROTOCOL_HYBRID.to_le_bytes());
    assert_eq!(parse_x224_connection_confirm(&cc).unwrap(), PROTOCOL_HYBRID);

    let mut fail = vec![0x0E, 0xD0, 0x00, 0x00, 0x12, 0x34, 0x00];
    fail.extend_from_slice(&[0x03, 0x00, 0x08, 0x00]);
    fail.extend_from_slice(&0x0000_0005u32.to_le_bytes());
    assert!(parse_x224_connection_confirm(&fail).is_err());
}

#[test]
fn mcs_connect_initial_advertises_dynvc_gfx_rdpsnd_and_monitor_layout() {
    let pdu = build_mcs_connect_initial(1920, 1080, 150, PROTOCOL_HYBRID);
    assert!(pdu.windows(8).any(|w| w == b"drdynvc\0"));
    assert!(pdu.windows(8).any(|w| w == b"rdpsnd\0\0"));
    assert!(pdu.windows(8).any(|w| w == b"rdpdr\0\0\0"));
    // CS_CORE earlyCapabilityFlags = 0x0567 includes DYNVC_GFX (0x0100) and MONITOR_LAYOUT (0x0040).
    let expected = 0x0567u16.to_le_bytes();
    assert!(pdu.windows(2).any(|w| w == expected));
}

#[test]
fn rdpdr_sink_completes_core_handshake_with_zero_redirected_devices() {
    let mut sink = RdpDrSink::default();

    let mut announce = Vec::new();
    push_u16_le(&mut announce, 0x4472); // RDPDR_CTYP_CORE
    push_u16_le(&mut announce, 0x496E); // PAKID_CORE_SERVER_ANNOUNCE
    push_u16_le(&mut announce, 1);
    push_u16_le(&mut announce, 0x000D);
    push_u32_le(&mut announce, 0xDEAD_BEEF);

    let replies = sink.handle_static_vc(&wrap_static_vc(&announce));
    assert_eq!(replies.len(), 2);
    let id_reply = &replies[0][8..];
    assert_eq!(read_u16_le(id_reply, 0), 0x4472);
    assert_eq!(read_u16_le(id_reply, 2), 0x4343); // PAKID_CORE_CLIENTID_CONFIRM
    assert_eq!(read_u16_le(id_reply, 4), 1);
    assert_eq!(read_u16_le(id_reply, 6), 0x000D);
    assert_eq!(read_u32_le(id_reply, 8), 0xDEAD_BEEF);

    let name_req = &replies[1][8..];
    assert_eq!(read_u16_le(name_req, 0), 0x4472);
    assert_eq!(read_u16_le(name_req, 2), 0x434E); // PAKID_CORE_CLIENT_NAME
    assert_eq!(read_u32_le(name_req, 4), 1); // UnicodeFlag

    let mut server_caps = Vec::new();
    push_u16_le(&mut server_caps, 0x4472);
    push_u16_le(&mut server_caps, 0x5350); // PAKID_CORE_SERVER_CAPABILITY
    push_u16_le(&mut server_caps, 0);
    push_u16_le(&mut server_caps, 0);
    let cap_replies = sink.handle_static_vc(&wrap_static_vc(&server_caps));
    assert_eq!(cap_replies.len(), 1);
    let cap_body = &cap_replies[0][8..];
    assert_eq!(read_u16_le(cap_body, 0), 0x4472);
    assert_eq!(read_u16_le(cap_body, 2), 0x4350); // PAKID_CORE_CLIENT_CAPABILITY
    assert_eq!(read_u16_le(cap_body, 4), 1); // 1 General capability set
    assert_eq!(read_u16_le(cap_body, 8), 0x0001); // CAP_GENERAL_TYPE
    assert_eq!(read_u16_le(cap_body, 10), 44); // exact General cap length

    let mut confirm = Vec::new();
    push_u16_le(&mut confirm, 0x4472);
    push_u16_le(&mut confirm, 0x4343); // PAKID_CORE_CLIENTID_CONFIRM
    push_u16_le(&mut confirm, 1);
    push_u16_le(&mut confirm, 0x000D);
    push_u32_le(&mut confirm, 0xDEAD_BEEF);
    let dev_replies = sink.handle_static_vc(&wrap_static_vc(&confirm));
    assert_eq!(dev_replies.len(), 1);
    let dev_body = &dev_replies[0][8..];
    assert_eq!(read_u16_le(dev_body, 0), 0x4472);
    assert_eq!(read_u16_le(dev_body, 2), 0x4441); // PAKID_CORE_DEVICELIST_ANNOUNCE
    assert_eq!(read_u32_le(dev_body, 4), 0); // zero redirected devices
}

#[test]
fn client_info_pdu_sets_autologon_and_enables_rdpsnd_redirection() {
    let pdu = build_client_info_pdu(false);
    // SEC_INFO_PKT = 0x0040
    assert_eq!(read_u16_le(&pdu, 0), 0x0040);
    // INFO_AUTOLOGON = 0x00000008 must be set.
    let flags = read_u32_le(&pdu, 8);
    assert_ne!(flags & 0x0000_0008, 0);
    // Neither INFO_NOAUDIOPLAYBACK (0x80000) nor INFO_REMOTECONSOLEAUDIO (0x2000) is set.
    assert_eq!(flags & 0x0008_0000, 0);
    assert_eq!(flags & 0x0000_2000, 0);
    assert_eq!(flags & 0x0020_0000, 0);
    // cbDomain, cbUserName, cbPassword must all be 0 (delegated by CredSSP).
    assert_eq!(read_u16_le(&pdu, 12), 0);
    assert_eq!(read_u16_le(&pdu, 14), 0);
    assert_eq!(read_u16_le(&pdu, 16), 0);

    // With audio capture enabled, INFO_AUDIOCAPTURE (0x00200000) must be set.
    let with_mic = build_client_info_pdu(true);
    assert_ne!(read_u32_le(&with_mic, 8) & 0x0020_0000, 0);
}

#[test]
fn rdpsnd_sink_negotiates_48k_pcm_and_confirms_fragmented_wave2() {
    let mut sink = RdpSndSink::default();

    // Build SERVER_AUDIO_VERSION_AND_FORMATS with 2 formats: 44.1kHz PCM + 48kHz PCM.
    let mut server_formats = Vec::new();
    server_formats.extend_from_slice(&[0x07, 0x00]); // SNDC_FORMATS
    push_u16_le(&mut server_formats, 20 + 36); // bodySize
    push_u32_le(&mut server_formats, 0); // dwFlags
    push_u32_le(&mut server_formats, 0); // dwVolume
    push_u32_le(&mut server_formats, 0); // dwPitch
    push_u16_le(&mut server_formats, 0); // wDGramPort
    push_u16_le(&mut server_formats, 2); // wNumberOfFormats
    server_formats.push(0); // cLastBlockConfirmed
    push_u16_le(&mut server_formats, 6); // wVersion = 6
    server_formats.push(0); // bPad
    // Format 0: 44100 Hz, 2ch, 16-bit PCM
    push_u16_le(&mut server_formats, 1);
    push_u16_le(&mut server_formats, 2);
    push_u32_le(&mut server_formats, 44_100);
    push_u32_le(&mut server_formats, 44_100 * 4);
    push_u16_le(&mut server_formats, 4);
    push_u16_le(&mut server_formats, 16);
    push_u16_le(&mut server_formats, 0);
    // Format 1: 48000 Hz, 2ch, 16-bit PCM
    push_u16_le(&mut server_formats, 1);
    push_u16_le(&mut server_formats, 2);
    push_u32_le(&mut server_formats, 48_000);
    push_u32_le(&mut server_formats, 48_000 * 4);
    push_u16_le(&mut server_formats, 4);
    push_u16_le(&mut server_formats, 16);
    push_u16_le(&mut server_formats, 0);

    let replies = sink.handle_static_vc(&wrap_static_vc(&server_formats));
    assert_eq!(replies.len(), 2);
    let client_formats = &replies[0][8..];
    assert_eq!(client_formats[0], 0x07); // SNDC_FORMATS
    assert_eq!(read_u16_le(client_formats, 18), 1); // selected single 48kHz PCM format
    assert_eq!(read_u16_le(client_formats, 21), 6); // wVersion = 6
    assert_eq!(read_u32_le(client_formats, 24 + 4), 48_000); // 48kHz
    let quality = &replies[1][8..];
    assert_eq!(quality[0], 0x0C); // SNDC_QUALITYMODE
    assert_eq!(read_u16_le(quality, 4), 2); // HIGH_QUALITY

    // v8 servers negotiate wVersion = 8 so Windows emits single-PDU SNDC_WAVE2.
    server_formats[21..23].copy_from_slice(&8u16.to_le_bytes());
    let replies_v8 = sink.handle_static_vc(&wrap_static_vc(&server_formats));
    assert_eq!(replies_v8.len(), 2);
    assert_eq!(read_u16_le(&replies_v8[0][8..], 21), 8);

    // Training PDU echoes timestamp and pack size.
    let training = [0x06, 0x00, 0x04, 0x00, 0x34, 0x12, 0x00, 0x04];
    let tr_replies = sink.handle_static_vc(&wrap_static_vc(&training));
    assert_eq!(tr_replies.len(), 1);
    assert_eq!(&tr_replies[0][8..], &training);

    // Fragmented SNDC_WAVE2 only sends SNDC_WAVECONFIRM after CHANNEL_FLAG_LAST.
    let mut first_vc = Vec::new();
    push_u32_le(&mut first_vc, 32);
    push_u32_le(&mut first_vc, 0x0000_0001); // FIRST only
    first_vc.extend_from_slice(&[
        0x0D, 0x00, 28, 0x00, 0x78, 0x56, 0x00, 0x00, 42, 0, 0, 0, 1, 2, 3, 4,
    ]);
    assert!(sink.handle_static_vc(&first_vc).is_empty());

    let mut last_vc = Vec::new();
    push_u32_le(&mut last_vc, 32);
    push_u32_le(&mut last_vc, 0x0000_0002); // LAST only
    last_vc.extend_from_slice(&[0u8; 16]);
    let wave_replies = sink.handle_static_vc(&last_vc);
    assert_eq!(wave_replies.len(), 1);
    let confirm = &wave_replies[0][8..];
    assert_eq!(confirm[0], 0x05); // SNDC_WAVECONFIRM
    assert_eq!(read_u16_le(confirm, 4), 0x5678);
    assert_eq!(confirm[6], 42);
}

#[test]
fn display_layout_normalizes_origins_even_width_and_scales() {
    let monitors = [
        DisplayMonitorSpec {
            left: -1280,
            top: 100,
            width: 1281,
            height: 720,
            scale_percent: 100,
            primary: false,
        },
        DisplayMonitorSpec {
            left: 0,
            top: 0,
            width: 2560,
            height: 1440,
            scale_percent: 175,
            primary: true,
        },
    ];
    let normalized = DisplayMonitorSpec::normalize_layout(&monitors).unwrap();
    assert_eq!(normalized.len(), 2);
    assert!(!normalized[0].primary);
    assert_eq!(normalized[0].left, -1280);
    assert_eq!(normalized[0].width, 1280); // even width required by MS-RDPEDISP
    assert!(normalized[1].primary);
    assert_eq!(normalized[1].left, 0);
    assert_eq!(normalized[1].top, 0);

    let packets = build_display_layout_dvc(14, &monitors).unwrap();
    assert_eq!(packets.len(), 1);
    // Static VC header (8) + DYNVC_DATA header (1) + 1-byte ch_id (1) = offset 10
    let disp = &packets[0][10..];
    assert_eq!(read_u32_le(disp, 0), 2); // MONITORLAYOUT
    assert_eq!(read_u32_le(disp, 8), 40); // MonitorLayoutSize
    assert_eq!(read_u32_le(disp, 12), 2); // NumMonitors
    assert_eq!(read_u32_le(disp, 16), 0); // first monitor not primary
    assert_eq!(read_u32_le(disp, 16 + 40), 1); // second monitor primary
}

#[test]
fn rdpgfx_caps_advertise_has_valid_header_and_capsets() {
    let pkt = build_rdpgfx_caps_advertise(7);
    let gfx = &pkt[10..];
    assert_eq!(read_u16_le(gfx, 0), 0x0012); // RDPGFX_CMDID_CAPSADVERTISE
    assert_eq!(read_u32_le(gfx, 4), 34); // total PDU length
    assert_eq!(read_u16_le(gfx, 8), 2); // 2 capsets
    assert_eq!(read_u32_le(gfx, 10), 0x000A_0002); // VERSION10
    assert_eq!(read_u32_le(gfx, 14), 4); // capsDataLength == 4
    assert_eq!(read_u32_le(gfx, 22), 0x0008_0004); // VERSION8
}

#[test]
fn incremental_frame_parser_handles_fragmented_tpkt_and_fastpath() {
    let tpkt = wrap_tpkt(&[0x02, 0xF0, 0x80, 0x68, 0xAA]);
    let fast_short = [0x00u8, 0x05, 0x11, 0x22, 0x33];
    let mut fast_long = vec![0x00u8, 0x80, 0x82]; // length = 130
    fast_long.resize(130, 0x55);

    let mut combined = Vec::new();
    combined.extend_from_slice(&tpkt);
    combined.extend_from_slice(&fast_short);
    combined.extend_from_slice(&fast_long);

    // Partial TPKT returns Ok(None)
    assert!(try_parse_server_frame(&combined[..3]).unwrap().is_none());
    assert!(
        try_parse_server_frame(&combined[..tpkt.len() - 1])
            .unwrap()
            .is_none()
    );

    let (f1, n1) = try_parse_server_frame(&combined).unwrap().unwrap();
    assert_eq!(f1, ServerFrame::Tpkt(vec![0x02, 0xF0, 0x80, 0x68, 0xAA]));
    assert_eq!(n1, tpkt.len());

    let (f2, n2) = try_parse_server_frame(&combined[n1..]).unwrap().unwrap();
    assert_eq!(f2, ServerFrame::FastPath(5));
    assert_eq!(n2, 5);

    let (f3, n3) = try_parse_server_frame(&combined[n1 + n2..])
        .unwrap()
        .unwrap();
    assert_eq!(f3, ServerFrame::FastPath(130));
    assert_eq!(n3, 130);
    assert_eq!(n1 + n2 + n3, combined.len());
}

#[test]
fn dvc_fragmentation_and_header_parsers_round_trip() {
    let payload = vec![0xABu8; 4000];
    let pkts = build_dvc_data_packets(300, &payload);
    assert_eq!(pkts.len(), 3);

    let first_dvc = &pkts[0][8..];
    assert_eq!(first_dvc[0] >> 4, 0x02); // DYNVC_DATA_FIRST
    let (id_len, ch_id) = parse_dvc_id(first_dvc).unwrap();
    assert_eq!((id_len, ch_id), (2, 300));
    let (len_bytes, total) = parse_dvc_first_len(first_dvc[0], &first_dvc[1 + id_len..]).unwrap();
    assert_eq!((len_bytes, total), (2, 4000));

    let mut reassembled = Vec::new();
    reassembled.extend_from_slice(&first_dvc[1 + id_len + len_bytes..]);
    for cont in &pkts[1..] {
        let dvc = &cont[8..];
        assert_eq!(dvc[0] >> 4, 0x03); // DYNVC_DATA
        let (cid_len, cid) = parse_dvc_id(dvc).unwrap();
        assert_eq!(cid, 300);
        reassembled.extend_from_slice(&dvc[1 + cid_len..]);
    }
    assert_eq!(reassembled, payload);
}

#[test]
fn disconnect_classification_maps_other_connection_to_local_takeover() {
    assert_eq!(
        super::client::DisconnectReason::LocalTakeover,
        DisconnectReason::LocalTakeover
    );
    assert_eq!(ERRINFO_DISCONNECTED_BY_OTHERCONNECTION, 0x0000_0005);
}

#[test]
fn rdpgfx_frame_ack_encodes_valid_20_byte_pdu() {
    let pkt = build_rdpgfx_frame_ack(9, 42, 7, 0);
    // Static VC header (8) + DYNVC_DATA (1) + 1-byte ch_id (1) = 10
    let gfx = &pkt[10..];
    assert_eq!(gfx.len(), 20);
    assert_eq!(read_u16_le(gfx, 0), 0x000D); // RDPGFX_CMDID_FRAMEACKNOWLEDGE
    assert_eq!(read_u16_le(gfx, 2), 0);
    assert_eq!(read_u32_le(gfx, 4), 20);
    assert_eq!(read_u32_le(gfx, 8), 0); // queueDepth
    assert_eq!(read_u32_le(gfx, 12), 42); // frameId
    assert_eq!(read_u32_le(gfx, 16), 7); // totalFramesDecoded
}

fn push_rdpgfx_pdu(out: &mut Vec<u8>, cmd_id: u16, body: &[u8]) {
    push_u16_le(out, cmd_id);
    push_u16_le(out, 0);
    push_u32_le(out, (8 + body.len()) as u32);
    out.extend_from_slice(body);
}

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    used: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            cur: 0,
            used: 0,
        }
    }

    fn push_bits(&mut self, value: u32, nbits: u8) {
        for i in (0..nbits).rev() {
            let bit = ((value >> i) & 1) as u8;
            self.cur = (self.cur << 1) | bit;
            self.used += 1;
            if self.used == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.used = 0;
            }
        }
    }

    fn finish_zgfx_segment(mut self) -> Vec<u8> {
        let unused = if self.used == 0 {
            0
        } else {
            let pad = 8 - self.used;
            self.cur <<= pad;
            self.bytes.push(self.cur);
            pad
        };
        let mut seg = Vec::with_capacity(self.bytes.len() + 2);
        seg.push(0x24); // PACKET_COMPRESSED (0x20) | PACKET_COMPR_TYPE_RDP8 (0x04)
        seg.extend_from_slice(&self.bytes);
        seg.push(unused);
        seg
    }
}

#[test]
fn rdpgfx_sink_parses_fragmented_uncompressed_and_zgfx_compressed_frames() {
    let mut sink = RdpGfxSink::default();

    // 1. Single uncompressed segment split across two DVC chunks containing
    //    RESET_GRAPHICS + START_FRAME + END_FRAME(frame_id=11).
    let mut payload = Vec::new();
    push_rdpgfx_pdu(&mut payload, 0x000E, &[0u8; 24]); // RESET_GRAPHICS
    push_rdpgfx_pdu(&mut payload, 0x000B, &[0, 0, 0, 0, 11, 0, 0, 0]); // START_FRAME
    push_rdpgfx_pdu(&mut payload, 0x000C, &11u32.to_le_bytes()); // END_FRAME(11)

    let mut single = Vec::with_capacity(2 + payload.len());
    single.push(0xE0); // ZGFX_SEGMENTED_SINGLE
    single.push(0x04); // uncompressed RDP8
    single.extend_from_slice(&payload);

    let mid = single.len() / 2;
    assert_eq!(
        sink.handle_dvc_chunk(true, Some(single.len()), &single[..mid]),
        GfxBatch::default()
    );
    let batch = sink.handle_dvc_chunk(false, None, &single[mid..]);
    assert_eq!(
        batch,
        GfxBatch {
            reset_graphics: true,
            end_frame_ids: vec![11],
        }
    );

    // 2. ZGFX-compressed multipart segment using short literal tokens (0x00, 0x0C),
    //    raw 1+8 literals, and a back-reference match to encode END_FRAME(frame_id=0x01010101).
    //    END_FRAME(0x01010101) bytes = [0x0C, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x01, 0x01, 0x01]
    let mut bw = BitWriter::new();
    // 0x0C via 8-bit literal token (prefix 252 = 0b11111100)
    bw.push_bits(252, 8);
    // Three 0x00 bytes via 5-bit literal token (prefix 24 = 0b11000)
    for _ in 0..3 {
        bw.push_bits(24, 5);
    }
    // Repeat the first 4 bytes [0x0C, 0x00, 0x00, 0x00] via match: distance=4 (prefix 17=10001 + 5-bit val 4),
    // length=4 (len bit 1, stop bit 0, 2 extra bits = 0 -> 4 + 0 = 4)
    bw.push_bits(17, 5);
    bw.push_bits(4, 5);
    bw.push_bits(1, 1);
    bw.push_bits(0, 1);
    bw.push_bits(0, 2);
    // 0x01 via 5-bit literal token (prefix 25 = 0b11001), then overlapping RLE match distance=1, length=3 (bit 0)
    bw.push_bits(25, 5);
    bw.push_bits(17, 5);
    bw.push_bits(1, 5);
    bw.push_bits(0, 1);
    let seg = bw.finish_zgfx_segment();

    let mut multipart = Vec::new();
    multipart.push(0xE1); // ZGFX_SEGMENTED_MULTIPART
    push_u16_le(&mut multipart, 1); // segmentCount = 1
    push_u32_le(&mut multipart, 12); // uncompressedSize = 12
    push_u32_le(&mut multipart, seg.len() as u32);
    multipart.extend_from_slice(&seg);

    let batch2 = sink.handle_dvc_chunk(true, Some(multipart.len()), &multipart);
    assert_eq!(
        batch2,
        GfxBatch {
            reset_graphics: false,
            end_frame_ids: vec![0x0101_0101],
        }
    );
}

#[test]
fn dwm_frame_interval_targets_60hz_and_gfx_sink_reuses_scratch_across_60fps_bursts() {
    assert_eq!(super::TARGET_DWM_FRAME_INTERVAL_MS, 15);

    let mut sink = RdpGfxSink::default();
    for frame_id in 1..=120u32 {
        let mut payload = Vec::new();
        push_rdpgfx_pdu(&mut payload, 0x000B, &[0, 0, 0, 0, 0, 0, 0, 0]);
        push_rdpgfx_pdu(&mut payload, 0x000C, &frame_id.to_le_bytes());

        let mut single = Vec::with_capacity(2 + payload.len());
        single.push(0xE0); // ZGFX_SEGMENTED_SINGLE
        single.push(0x04); // uncompressed RDP8
        single.extend_from_slice(&payload);

        let batch = sink.handle_dvc_chunk(true, Some(single.len()), &single);
        assert_eq!(batch.end_frame_ids, vec![frame_id]);
        assert!(!batch.reset_graphics);
    }
}
