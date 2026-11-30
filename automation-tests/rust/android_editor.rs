use crate::editor::editor_store_tests::session;

use super::*;

#[tokio::test]
async fn ocr_has_one_owner_and_reuses_uplink_after_a_successful_reply() {
    let hub = Arc::new(Hub::default());
    let session = session();
    let terminal = hub.open(&session, "ocr".to_owned()).unwrap();
    let mut inbox = terminal.link.terminal_inbox.lock().await;
    terminal
        .link
        .to_browser
        .try_send(Bytes::from_static(b"stale"))
        .unwrap();
    let request = hub.request(&session, "ocr", Bytes::from_static(b"png"));
    let client = async {
        assert_eq!(inbox.recv().await.unwrap(), Bytes::from_static(b"png"));
        assert!(hub.claim(&session, "ocr").is_none());
        terminal
            .link
            .to_browser
            .send(Bytes::from_static(b"response"))
            .await
            .unwrap();
    };
    let (reply, ()) = timeout(Duration::from_secs(1), async {
        tokio::join!(request, client)
    })
    .await
    .unwrap();
    assert_eq!(reply.unwrap(), Bytes::from_static(b"response"));
    assert!(!*terminal.link.closed.borrow());
    assert!(hub.claim(&session, "ocr").is_some());
}

#[tokio::test]
async fn canceled_ocr_closes_only_its_generation_and_drops_late_replies() {
    let hub = Arc::new(Hub::default());
    let mut session = session();
    let old = hub.open(&session, "ocr".to_owned()).unwrap();
    let mut inbox = old.link.terminal_inbox.lock().await;
    {
        let request = hub.request(&session, "ocr", Bytes::from_static(b"png"));
        tokio::pin!(request);
        tokio::select! {
            received = inbox.recv() => assert_eq!(received.unwrap(), Bytes::from_static(b"png")),
            _ = &mut request => panic!("OCR reply arrived without a terminal reply"),
            _ = tokio::time::sleep(Duration::from_secs(1)) => panic!("OCR request did not reach the terminal"),
        }
    }
    assert!(*old.link.closed.borrow());
    assert!(hub.claim(&session, "ocr").is_none());
    session.instance = Some(Uuid::new_v4());
    let replacement = hub.open(&session, "ocr".to_owned()).unwrap();
    old.link
        .to_browser
        .try_send(Bytes::from_static(b"late"))
        .unwrap();
    drop(inbox);
    drop(old);
    assert!(
        replacement
            .link
            .browser_inbox
            .lock()
            .await
            .try_recv()
            .is_err()
    );
    session.instance = Some(Uuid::new_v4());
    assert!(hub.claim(&session, "ocr").is_none());
    assert!(!*replacement.link.closed.borrow());
}
