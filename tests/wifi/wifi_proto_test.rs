// Host-side unit tests for the pure AR9271 protocol module.
//
// Build and run with tests/wifi/run.sh (uses the host rustc, no kernel
// target and no hardware).  The same checks are available on a running
// FerrumOS kernel through `wifi selftest`.

#[path = "../../kernel/src/wifi.rs"]
mod wifi;

use wifi::*;

#[test]
fn config_descriptor_matches_the_ar9271_shape() {
    assert_eq!(TEST_CONFIG.len(), 60);
    let cfg = parse_config(&TEST_CONFIG).expect("six-endpoint config must parse");
    assert_eq!(cfg.config_value, 1);
    assert_eq!(cfg.interface, 0);
    assert_eq!(cfg.alternate, 0);
    assert_eq!(cfg.endpoint_count, 6);
    assert_eq!(cfg.bulk_out.addr, EP_BULK_OUT);
    assert_eq!(cfg.bulk_out.max_packet, 512);
    assert!(cfg.bulk_out.is_bulk());
    assert_eq!(cfg.bulk_in.addr, EP_BULK_IN);
    assert_eq!(cfg.bulk_in.max_packet, 512);
    assert_eq!(cfg.reg_in.addr, EP_REG_IN);
    assert_eq!(cfg.reg_in.max_packet, 64);
    assert!(cfg.reg_in.is_interrupt());
    assert_eq!(cfg.reg_out.addr, EP_REG_OUT);
    assert_eq!(cfg.reg_out.max_packet, 64);
    assert!(cfg.reg_out.is_interrupt());
}

#[test]
fn config_descriptor_rejects_every_truncation_without_panicking() {
    for n in 0..TEST_CONFIG.len() {
        let _ = parse_config(&TEST_CONFIG[..n]);
    }
}

#[test]
fn config_descriptor_rejects_wrong_shape() {
    let mut missing = TEST_CONFIG;
    missing[41] = 0x07; // EP4 address -> EP7
    assert!(parse_config(&missing).is_err());

    let mut wrong_type = TEST_CONFIG;
    wrong_type[21] = 0x00; // EP1 bulk -> control
    assert!(parse_config(&wrong_type).is_err());

    let mut missing_in = TEST_CONFIG;
    missing_in[27] = 0x02; // EP2 IN 0x82 -> OUT 0x02
    assert!(parse_config(&missing_in).is_err());

    let mut no_vendor = TEST_CONFIG;
    no_vendor[14] = 0x00;
    assert!(parse_config(&no_vendor).is_err());

    let mut huge = TEST_CONFIG;
    huge[2] = 0xff;
    huge[3] = 0xff;
    assert!(parse_config(&huge).is_err());
}

#[test]
fn usb_ids_are_classified_per_chip() {
    assert_eq!(classify_device(0x0cf3, 0x9271), Chip::Ar9271);
    assert_eq!(classify_device(0x0846, 0x9030), Chip::Ar9271);
    assert_eq!(classify_device(0x0cf3, 0x7010), Chip::Ar7010);
    assert_eq!(classify_device(0x0cf3, 0x20ff), Chip::Storage);
    assert_eq!(classify_device(0x1234, 0x5678), Chip::Unknown);
}

#[test]
fn firmware_plan_is_exact_and_bounded() {
    let chunks = FirmwareChunks::new(51_008).expect("real firmware size accepted");
    let all: Vec<FirmwareChunk> = chunks.collect();
    assert_eq!(all.len(), 13);
    assert_eq!(all.iter().map(|c| c.length).sum::<usize>(), 51_008);
    assert_eq!(all[0].offset, 0);
    assert_eq!(all[0].address, FIRMWARE_BASE_ADDR);
    assert_eq!(all[12].offset, 49_152);
    assert_eq!(all[12].length, 1_856);
    assert_eq!(all[12].address, 0x0050_d000);
    assert_eq!(firmware_complete_value(), 0x9030);
    assert!(FirmwareChunks::new(0).is_err());
    assert!(FirmwareChunks::new(FIRMWARE_MIN - 1).is_err());
    assert!(FirmwareChunks::new(FIRMWARE_MAX + 1).is_err());
}

#[test]
fn htc_round_trip_and_bounds() {
    let mut out = [0u8; 64];
    assert_eq!(encode_htc_header(&mut out, 0, 0, 10).unwrap(), 8);
    assert_eq!(&out[..8], &[0, 0, 0, 10, 0, 0, 0, 0]);
    assert!(encode_htc_header(&mut out[..4], 0, 0, 10).is_err());
    assert!(encode_htc_header(&mut out, 22, 0, 10).is_err());

    let connect = build_connect_service(WMI_CONTROL_SVC, 0, 3, 4);
    assert_eq!(
        connect,
        [0x00, 0x02, 0x01, 0x00, 0x00, 0x00, 0x03, 0x04, 0x00, 0x00]
    );
    let total = encode_htc_frame(&mut out, 0, 0, &connect).unwrap();
    let f = parse_htc_frame(&out[..total]).unwrap();
    assert_eq!(f.header.endpoint, 0);
    assert_eq!(f.header.payload_len, 10);
    assert_eq!(f.payload, &connect);

    for n in 0..total {
        assert!(parse_htc_frame(&out[..n]).is_err() || n >= 8);
    }
    for n in 0..64 {
        let mut buf = [0u8; 64];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(n as u8);
        }
        let _ = parse_htc_frame(&buf[..n]);
    }
}

#[test]
fn htc_messages_parse_and_reject_malformed() {
    let ready = [0x00, 0x01, 0x00, 0x21, 0x00, 0x40, 0x16, 0x00];
    let r = parse_ready(&ready).unwrap();
    assert_eq!(r.credits, 33);
    assert_eq!(r.credit_size, 64);
    assert_eq!(r.max_endpoints, 22);
    assert!(parse_ready(&[0, 2, 0, 33, 0, 64, 22, 0]).is_err());
    assert!(parse_ready(&ready[..7]).is_err());

    let resp = [0x00, 0x03, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00, 0x00];
    let r = parse_connect_response(&resp).unwrap();
    assert_eq!(r.service_id, WMI_CONTROL_SVC);
    assert_eq!(r.endpoint, 1);
    assert_eq!(r.max_msg_len, 512);
    let failed = parse_connect_response(&[0, 3, 1, 0, 1, 1, 2, 0, 0, 0]).unwrap();
    assert_eq!(failed.status, 1);
    assert!(parse_connect_response(&[0, 3, 1, 0, 0, 0, 2, 0, 0, 0]).is_err()); // endpoint 0
    assert!(parse_connect_response(&resp[..9]).is_err());

    assert_eq!(build_config_pipe(1, 33), [0x00, 0x05, 0x01, 0x21]);
    assert_eq!(build_setup_complete(), [0x00, 0x04]);
}

#[test]
fn wmi_header_and_firmware_version() {
    let mut buf = [0u8; 4];
    assert_eq!(encode_wmi_header(&mut buf, WMI_GET_FW_VERSION_CMD, 1).unwrap(), 4);
    let h = parse_wmi_header(&buf).unwrap();
    assert_eq!(h.command_id, 3);
    assert_eq!(h.sequence, 1);
    let v = parse_fw_version(&[0x00, 0x01, 0x00, 0x04]).unwrap();
    assert_eq!(v.major, 1);
    assert_eq!(v.minor, 4);
    assert!(parse_wmi_header(&[0, 3, 0]).is_err());
    assert!(parse_fw_version(&[0, 1]).is_err());
}

#[test]
fn dot11_headers_and_fcs() {
    let mut frame = [0u8; 28];
    frame[0] = 0x08; // data
    frame[1] = 0x01; // ToDS
    frame[4..10].copy_from_slice(&[0x02, 0, 0, 0, 0, 1]);
    frame[10..16].copy_from_slice(&[0x02, 0, 0, 0, 0, 2]);
    frame[16..22].copy_from_slice(&[0x02, 0, 0, 0, 0, 3]);
    let f = parse_dot11(&frame, true).unwrap();
    assert!(f.header.is_data());
    assert!(f.header.to_ds());
    assert!(!f.header.from_ds());
    assert_eq!(f.header.header_len, 24);
    assert_eq!(f.header.addr1, [0x02, 0, 0, 0, 0, 1]);
    assert_eq!(f.body.len(), 0);
    assert_eq!(f.fcs, Some([0, 0, 0, 0]));

    let mut qos = [0u8; 26];
    qos[0] = 0x88;
    let f = parse_dot11(&qos, false).unwrap();
    assert!(f.header.is_qos_data());
    assert_eq!(f.header.header_len, 26);

    for n in 0..40 {
        let mut buf = [0u8; 40];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(91).wrapping_add(n as u8);
        }
        buf[0] &= 0xfc; // keep version 0 for some inputs
        let _ = parse_dot11(&buf[..n], n % 2 == 0);
    }
}

#[test]
fn rsn_wpa2_psk_ccmp_and_ccmp_header() {
    let rsn = [
        0x01, 0x00, 0x00, 0x0f, 0xac, 0x04, 0x01, 0x00, 0x00, 0x0f, 0xac, 0x04, 0x01, 0x00, 0x00,
        0x0f, 0xac, 0x02, 0x00, 0x00,
    ];
    let r = parse_rsn(&rsn).unwrap();
    assert!(r.group_ccmp);
    assert!(r.pairwise_ccmp);
    assert!(r.akm_psk);
    assert!(!r.akm_sae);
    assert!(!r.mfpc);

    let mut bad = rsn;
    bad[1] = 2;
    assert!(parse_rsn(&bad).is_err());
    assert!(parse_rsn(&rsn[..3]).is_err());
    for n in 0..rsn.len() {
        let _ = parse_rsn(&rsn[..n]);
    }

    let c = parse_ccmp_header(&[0x01, 0x00, 0x00, 0x20, 0, 0, 0, 0]).unwrap();
    assert_eq!(c.key_id, 0);
    assert_eq!(c.pn, 1);
    assert!(parse_ccmp_header(&[0; 8]).is_err());
}

#[test]
fn information_elements_are_bounded() {
    let mut it = IeIter::new(&[0, 4, b't', b'e', b's', b't', 3, 1, 6]);
    assert_eq!(it.next().unwrap().body, b"test");
    assert_eq!(it.next().unwrap().body, [6]);
    assert!(it.next().is_none());
    assert!(!it.malformed());

    let mut bad = IeIter::new(&[0, 4, 1]);
    assert!(bad.next().is_none());
    assert!(bad.malformed());

    let mut overflow = IeIter::new(&[0, 255, 0]);
    assert!(overflow.next().is_none());
    assert!(overflow.malformed());
}

#[test]
fn built_in_selftest_passes() {
    let mut failures = 0u32;
    let mut count = 0u32;
    let reported = wifi::selftest(&mut |_name, ok| {
        count += 1;
        if !ok {
            failures += 1;
        }
    });
    assert_eq!(reported, 0);
    assert_eq!(failures, 0);
    assert!(count >= 30, "expected the full parser/framing matrix");
}
