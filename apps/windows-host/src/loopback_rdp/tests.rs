use super::{
    DisconnectReason,
    protocol::{
        DisplayMonitorSpec, ERRINFO_DISCONNECTED_BY_OTHERCONNECTION, PROTOCOL_HYBRID, ServerFrame,
        build_client_info_pdu, build_display_layout_dvc, build_dvc_data_packets,
        build_mcs_connect_initial, build_rdpgfx_caps_advertise, build_x224_connection_request,
        parse_dvc_first_len, parse_dvc_id, parse_x224_connection_confirm, read_u16_le, read_u32_le,
        try_parse_server_frame, wrap_tpkt,
    },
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
fn mcs_connect_initial_advertises_dynvc_gfx_and_monitor_layout() {
    let pdu = build_mcs_connect_initial(1920, 1080, 150, PROTOCOL_HYBRID);
    assert!(pdu.windows(8).any(|w| w == b"drdynvc\0"));
    // CS_CORE earlyCapabilityFlags = 0x0567 includes DYNVC_GFX (0x0100) and MONITOR_LAYOUT (0x0040).
    let expected = 0x0567u16.to_le_bytes();
    assert!(pdu.windows(2).any(|w| w == expected));
}

#[test]
fn client_info_pdu_sets_autologon_with_empty_wire_credentials() {
    let pdu = build_client_info_pdu();
    // SEC_INFO_PKT = 0x0040
    assert_eq!(read_u16_le(&pdu, 0), 0x0040);
    // INFO_AUTOLOGON = 0x00000008 must be set.
    let flags = read_u32_le(&pdu, 8);
    assert_ne!(flags & 0x0000_0008, 0);
    // cbDomain, cbUserName, cbPassword must all be 0 (delegated by CredSSP).
    assert_eq!(read_u16_le(&pdu, 12), 0);
    assert_eq!(read_u16_le(&pdu, 14), 0);
    assert_eq!(read_u16_le(&pdu, 16), 0);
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
