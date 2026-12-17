//! `deployvera-agent`: konteyner durumunu stdout'a JSON satırları olarak yazar, hataları stderr'e.
//! Docker adresi `DOCKER_HOST` ile değiştirilebilir (varsayılan yerel soket).

use agent::{docker, state::Change, state::Containers};
use std::time::Duration;

const RECONNECT_DELAY: Duration = Duration::from_secs(2);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), bollard::errors::Error> {
    let client = bollard::Docker::connect_with_local_defaults()?;
    let mut containers = Containers::default();
    loop {
        // Listeden önce alınan an: liste ile akış arasındaki olaylar da tekrar oynatılır.
        let since = docker::unix_now();
        match docker::snapshot(&client).await {
            Ok(snapshot) => containers.replace(since, snapshot).into_iter().for_each(print),
            Err(error) => {
                eprintln!("konteyner listesi alınamadı: {error}");
                tokio::time::sleep(RECONNECT_DELAY).await;
                continue;
            }
        }
        tokio::select! {
            result = docker::follow(&client, &mut containers, since, print) => match result {
                Ok(()) => eprintln!("olay akışı kapandı, yeniden bağlanılıyor"),
                Err(error) => eprintln!("olay akışı koptu ({error}), yeniden bağlanılıyor"),
            },
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

fn print(change: Change) {
    match serde_json::to_string(&change) {
        Ok(line) => println!("{line}"),
        Err(error) => eprintln!("değişiklik yazılamadı: {error}"),
    }
}
