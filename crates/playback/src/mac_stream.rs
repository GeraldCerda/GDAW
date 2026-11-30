use std::sync::mpsc;
use std::thread;

pub(crate) struct StreamLease {
    _release: mpsc::Sender<()>,
}

pub(crate) fn own_stream<T: Send + 'static>(
    open: impl FnOnce(&mut Option<cpal::Stream>, StreamLease) -> T + Send + 'static,
) -> Result<T, String> {
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel();
    thread::Builder::new().name("gdaw-coreaudio-owner".into()).spawn(move || {
        let mut stream = None;
        let result = open(&mut stream, StreamLease { _release: release_tx });
        if result_tx.send(result).is_ok() && stream.is_some() {
            let _ = release_rx.recv();
        }
        drop(stream);
    }).map_err(|e| e.to_string())?;
    result_rx.recv().map_err(|e| e.to_string())
}
