use multidrive_core::IdempotencyLedger;
use multidrive_scrcpy::ControlWriterActor;
use std::sync::Arc;
use tokio::{
    io::AsyncReadExt,
    time::{Duration, timeout},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_retries_with_slow_reader() {
    timeout(Duration::from_secs(30), async {
        const TOTAL: usize = 20_000;
        const STREAMS: usize = 32;
        let (out, mut input) = tokio::io::duplex(8);
        let writer = ControlWriterActor::spawn(out, 4);
        let ledger = Arc::new(IdempotencyLedger::new(TOTAL));
        let mut tasks = tokio::task::JoinSet::new();
        for producer in 0..64 {
            let writer = writer.clone();
            let ledger = ledger.clone();
            tasks.spawn(async move {
                let mut acknowledged = 0;
                for i in ((producer % STREAMS)..TOTAL).step_by(STREAMS) {
                    let socket = writer.clone();
                    let result = ledger
                        .execute(&i.to_string(), move || async move {
                            socket.send(i.to_be_bytes().to_vec()).await.unwrap();
                            i
                        })
                        .await
                        .unwrap();
                    assert_eq!(i, result);
                    acknowledged += 1;
                }
                acknowledged
            });
        }
        // Hold the drain until producers have exhausted all queue slots.
        while writer.capacity() != 0 {
            tokio::task::yield_now().await
        }
        assert!(ledger.len() <= STREAMS + 1);
        drop(writer);
        let mut next: Vec<_> = (0..STREAMS).collect();
        for _ in 0..TOTAL {
            let mut buf = [0; size_of::<usize>()];
            input.read_exact(&mut buf).await.unwrap();
            let actual = usize::from_be_bytes(buf);
            let expected = &mut next[actual % STREAMS];
            assert_eq!(actual, *expected);
            *expected += STREAMS;
        }
        let mut acknowledgements = 0;
        while let Some(res) = tasks.join_next().await {
            acknowledgements += res.unwrap()
        }
        assert_eq!(acknowledgements, 2 * TOTAL);
        assert_eq!(ledger.len(), TOTAL);
        assert_eq!(ledger.capacity(), TOTAL);
        assert_eq!(input.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_burst_is_pending_before_reader_starts() {
    const COUNT: usize = 20_000;
    timeout(Duration::from_secs(60), async {
        let (socket, mut reader) = tokio::io::duplex(1);
        let writer = ControlWriterActor::spawn(socket, 16);
        let ledger = Arc::new(IdempotencyLedger::new(COUNT));
        let mut tasks = tokio::task::JoinSet::new();
        for producer in 0..64 {
            let ledger = ledger.clone();
            let writer = writer.clone();
            tasks.spawn(async move {
                let writes = ((producer % 32)..COUNT).step_by(32).map(|i| {
                    let ledger = ledger.clone();
                    let writer = writer.clone();
                    async move {
                        let ack = ledger
                            .execute(&i.to_string(), move || async move {
                                writer
                                    .send((i as u32).to_be_bytes().to_vec())
                                    .await
                                    .unwrap();
                                i
                            })
                            .await
                            .unwrap();
                        assert_eq!(ack, i);
                    }
                });
                futures::future::join_all(writes).await;
            });
        }
        while ledger.len() < COUNT || writer.capacity() != 0 {
            tokio::task::yield_now().await
        }
        assert_eq!(tasks.len(), 64);
        drop(writer);
        let mut seen = vec![false; COUNT];
        for _ in 0..COUNT {
            let i = reader.read_u32().await.unwrap() as usize;
            assert!(!std::mem::replace(&mut seen[i], true), "duplicate {i}");
        }
        tasks.join_all().await;
        assert!(seen.iter().all(|&b| b));
        assert_eq!(reader.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .unwrap()
}
