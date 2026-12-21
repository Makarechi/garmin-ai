// Fabricated schema-1 watch export with a missing middle bin and partial last bin.
pub fn synthetic(end: u32, id: u32, verified: bool) -> Vec<u8> {
    let mut body = Vec::new();
    if verified {
        body.extend([0x40, 0, 0, 207, 0, 2, 1, 16, 13, 3, 1, 2, 0]);
        body.extend(0x7458_05cf_26ed_4d65_9432_aa5b_6f63_d3a1_u128.to_be_bytes());
        body.push(0);
    }
    let session = [
        (0, 1, "snm_schema"),
        (2, 4, "snm_session_id"),
        (5, 4, "snm_elapsed_ms"),
        (6, 4, "snm_valid_ms"),
        (7, 4, "snm_snore_ms"),
        (8, 4, "snm_episodes"),
        (26, 33, "snm_app_id"),
        (30, 88, "snm_metadata"),
    ];
    let lap = [
        (40, 4, "snm_chunk_session"),
        (41, 2, "snm_chunk_start"),
        (42, 1, "snm_chunk_count"),
        (43, 64, "snm_valid_bins"),
        (44, 64, "snm_snore_bins"),
        (45, 64, "snm_episode_bins"),
    ];
    body.extend([
        0x40, 0, 0, 206, 0, 5, 0, 1, 2, 1, 1, 2, 2, 1, 2, 3, 24, 7, 14, 2, 132,
    ]);
    for &(number, _, name) in session.iter().chain(lap.iter().filter(|_| verified)) {
        let base = match number {
            0 | 42 => 2,
            26 => 7,
            41 => 132,
            _ => 134,
        };
        body.extend([0, 0, number, base]);
        body.extend(name.bytes());
        body.resize(body.len() + 24 - name.len(), 0);
        body.extend([if number < 40 { 18 } else { 19 }, 0]);
    }
    body.extend([0x61, 0, 0, 19, 0, 0, 6]);
    for (number, width, _) in lap {
        body.extend([number, width, 0]);
    }
    body.push(1);
    body.extend(id.to_le_bytes());
    body.extend([0, 0, 3]);
    for (a, b) in [(300_000u32, 20_000u32), (2500, 1000), (1, 1)] {
        body.extend(a.to_le_bytes());
        body.extend([0; 4]);
        body.extend(b.to_le_bytes());
        body.extend([0; 52]);
    }
    body.extend([0x62, 0, 0, 18, 0, 0, 8]);
    for (number, width, _) in session {
        body.extend([number, width, 0]);
    }
    body.extend([2, 1]);
    for value in [id, 620_000, 320_000, 3500, 2] {
        body.extend(value.to_le_bytes());
    }
    body.extend(b"745805cf26ed4d659432aa5b6f63d3a1\0");
    for value in [
        3,
        end - 620,
        end,
        1,
        1,
        300_000,
        3,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        9000,
        8000,
        1018,
        end + 1000,
        16000,
        620_000,
    ] {
        body.extend(value.to_le_bytes());
    }
    let mut file = vec![12, 32, 0, 0];
    file.extend(u32::try_from(body.len()).unwrap_or_default().to_le_bytes());
    file.extend(b".FIT");
    file.extend(body);
    file.extend(
        crc::Crc::<u16>::new(&crc::CRC_16_ARC)
            .checksum(&file)
            .to_le_bytes(),
    );
    file
}
