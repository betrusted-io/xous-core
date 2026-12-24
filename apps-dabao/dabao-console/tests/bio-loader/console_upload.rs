use super::*;

// addi t0,t0,1; jal zero,-4. The second image crosses a chunk boundary.
const LOOP: [u8; 8] = [0x93, 0x82, 0x12, 0x00, 0x6f, 0xf0, 0xdf, 0xff];
const LONG: [u8; 144] = {
    let mut code = [0; 144];
    let mut i = 0;
    while i < code.len() {
        code[i] = LOOP[i % 8];
        i += 1;
    }
    code
};
const IMAGES: [&[u8]; 2] = [&LOOP, &LONG];

fn wire(index: usize, data: &[u8]) -> String {
    use base64::Engine;
    let mut bytes = (index as u16).to_be_bytes().to_vec();
    bytes.extend_from_slice(data);
    bytes.resize(66, 0);
    bytes.extend_from_slice(&crc32fast::hash(&bytes).to_be_bytes());
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn receive(loader: &mut loader::BioLoader, image: &[u8]) {
    assert_eq!(command(loader, "ready"), "OK");
    receive_chunks(loader, image);
}

fn receive_chunks(loader: &mut loader::BioLoader, image: &[u8]) {
    for (i, chunk) in image.chunks(64).enumerate() {
        assert_eq!(command(loader, &wire(i, chunk)), "OK");
    }
}

fn padded(image: &[u8]) -> Vec<u8> {
    let mut expected = image.to_vec();
    expected.resize(0xf00, 0);
    expected
}

fn saved_image() -> Vec<u8> { board(|b| dabao::APP_BIO_CODE_INDICES.flat_map(|k| b.keys[&k]).collect()) }

fn boot() -> loader::BioLoader {
    // Recreate volatile hardware and command state, keeping only persistent keys.
    board(|b| {
        let keys = std::mem::take(&mut b.keys);
        *b = Board { keys, ..Board::default() };
    });
    loader::BioLoader::new()
}

fn check_pad_retry(image: &[u8], pins: &str) {
    saved_board();
    let mut loader = boot();
    assert_eq!(command(&mut loader, "ready"), "OK");
    assert_eq!(command(&mut loader, pins), "OK");
    assert_eq!(command(&mut loader, "clk 200000"), "OK");
    receive_chunks(&mut loader, image);
    assert_eq!(command(&mut loader, "pad"), "SUCCESS"); // peer loses this reply
    assert!(saved_image() == padded(image), "saved machine code differs");
    let writes = board(|b| b.writes);
    assert_eq!(command(&mut loader, "pad"), "SUCCESS");
    assert!(saved_image() == padded(image), "saved machine code differs");
    assert_eq!(board(|b| b.writes), writes);
    assert_eq!(command(&mut loader, "reload"), "BIO load successful");
    assert_eq!(board(|b| b.core_image.clone()), padded(image));
    drop(loader);
    let mut loader = boot();
    board(|b| {
        assert!(b.running);
        assert_eq!(b.core_image, padded(image));
    });
    assert!(command(&mut loader, "pad").starts_with("ERR "));
    assert_eq!(board(|b| b.writes), 0);
}

#[test]
fn short_image_pad_retry_and_reboot() { check_pad_retry(IMAGES[0], "pin 4 11"); }

#[test]
fn multi_chunk_pad_retry_and_reboot() { check_pad_retry(IMAGES[1], "pin 5"); }

#[test]
fn empty_or_gapped_upload_cannot_commit() {
    for image in IMAGES {
        saved_board();
        let mut loader = boot();
        receive(&mut loader, image);
        assert_eq!(command(&mut loader, "pad"), "SUCCESS");
        let writes = board(|b| b.writes);
        assert_eq!(command(&mut loader, "ready"), "OK");
        assert!(command(&mut loader, "pad").starts_with("ERR "));
        assert_eq!(command(&mut loader, &wire(1, &image[..8])), "OK");
        assert!(command(&mut loader, "pad").starts_with("ERR "));
        assert_eq!(board(|b| b.writes), writes);
        assert_eq!(saved_image(), padded(image));
    }
}

#[test]
fn interrupted_upload_does_not_contribute_stale_chunks_to_the_next_session() {
    for image in IMAGES {
        saved_board();
        let mut loader = boot();
        receive(&mut loader, &[0xcc; 384]); // host disconnects before pad
        receive(&mut loader, image);
        assert_eq!(command(&mut loader, "pad"), "SUCCESS");
        assert_eq!(saved_image(), padded(image));
        assert_eq!(command(&mut loader, "reload"), "BIO load successful");
        assert_eq!(board(|b| b.core_image.clone()), padded(image));
    }
}

#[test]
fn payload_failure_and_recovery() { check_save_failure(Fault::Write(5), "code"); }

#[test]
fn valid_flag_failure_and_recovery() { check_save_failure(Fault::Publish, "valid flag"); }

fn check_save_failure(fault: Fault, label: &str) {
    for (i, image) in IMAGES.into_iter().enumerate() {
        for reboot in [false, true] {
            saved_board();
            let mut loader = boot();
            receive(&mut loader, IMAGES[1 - i]); // start with a valid previous image
            assert_eq!(command(&mut loader, "pad"), "SUCCESS");
            receive(&mut loader, image);
            board(|b| b.faults.push_back(fault.clone()));
            let result = command(&mut loader, "pad");
            assert!(result.starts_with("ERR ") && result.contains(label), "{result}");
            assert_ne!(board(|b| b.keys[&dabao::APP_BIO_CODE_VALID][0]), 1);
            if reboot {
                drop(loader);
                loader = boot();
                assert!(!board(|b| b.running));
                assert!(command(&mut loader, "reload").starts_with("ERR "));
                assert!(command(&mut loader, "pad").starts_with("ERR "));
                receive(&mut loader, image);
            }
            assert_eq!(command(&mut loader, "pad"), "SUCCESS");
            assert_eq!(saved_image(), padded(image));
            drop(loader);
            let _restarted = boot();
            assert_eq!(board(|b| b.core_image.clone()), padded(image));
        }
    }
}

#[test]
fn failed_invalidation_preserves_previous_image() {
    for (i, image) in IMAGES.into_iter().enumerate() {
        saved_board();
        let mut loader = boot();
        receive(&mut loader, image);
        assert_eq!(command(&mut loader, "pad"), "SUCCESS");
        receive(&mut loader, IMAGES[1 - i]);
        board(|b| b.faults.push_back(Fault::Write(dabao::APP_BIO_CODE_VALID)));
        assert!(command(&mut loader, "pad").starts_with("ERR "));
        assert_eq!(saved_image(), padded(image));
        drop(loader);
        let _restarted = boot();
        assert_eq!(board(|b| b.core_image.clone()), padded(image));
    }
}

#[test]
fn full_image_final_chunk_replay_is_idempotent() {
    let image: Vec<_> = (0..0xf00).map(|i| (i / 64 + i) as u8).collect();
    saved_board();
    let mut loader = boot();
    receive(&mut loader, &image[..image.len() - 64]);
    let last = wire(59, &image[59 * 64..]);
    assert_eq!(command(&mut loader, &last), "SUCCESS");
    let writes = board(|b| b.writes);
    assert_eq!(command(&mut loader, &last), "SUCCESS");
    assert_eq!(command(&mut loader, "pad"), "SUCCESS");
    assert_eq!(saved_image(), image);
    assert_eq!(board(|b| b.writes), writes);
}

#[test]
fn failed_pin_and_clock_writes_report_the_reason() {
    saved_board();
    let mut loader = boot();
    for (key, cmd) in [(dabao::APP_BIO_PINS_INDEX, "pin 1 5"), (dabao::APP_BIO_CLK_INDEX, "clk 100000")] {
        let old = board(|b| b.keys[&key]);
        board(|b| b.faults.push_back(Fault::Write(key)));
        let reply = command(&mut loader, cmd);
        assert!(reply.starts_with("ERR ") && reply.contains("Error"), "{reply}");
        assert_eq!(board(|b| b.keys[&key]), old);
        assert_eq!(command(&mut loader, cmd), "OK");
    }
}
