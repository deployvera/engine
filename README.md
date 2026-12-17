# DeployVera motoru

Coolify'ın yerini alacak platform motoru: sunucu başına ajan, edge, derleyici ve zamanlayıcı.
Mimari, karşılaştırmalar ve geçiş planı: [docs/mimari.md](docs/mimari.md).

Durum: Aşama 1 (depo, belge, iskelet). Üretime hiçbir şey kurulu değil.

| Crate | Ne | Durum |
|---|---|---|
| `crates/agent` | Docker olaylarını sorgulamadan dinler, konteyner durumunu JSON satırı olarak yazar | Çalışıyor |
| `crates/scheduler` | Yerleştirme kuralı (`pickServer()` + drain) | Kural ve testleri |
| `crates/edge` | Sabit IP'li giriş, yönlendirme, statik siteler | Yalnız belge |
| `crates/builder` | BuildKit ile derleme, kayıt deposuna push | Yalnız belge |

## Çalıştırma

```bash
cargo run -p agent --bin deployvera-agent
```

Yerel Docker'a bağlanır (`DOCKER_HOST` ile değiştirilebilir); önce mevcut konteynerleri `snapshot`
olarak, sonra her değişikliği bir satır olarak yazar:

```json
{"time":1766000000,"id":"3f2c…","name":"web","image":"nginx:1","action":"die","state":"exited","exit_code":137}
```

## Denetimler

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
DOCKER_TESTS=1 cargo test --workspace --locked
```

`DOCKER_TESTS=1` olmadan gerçek Docker'a karşı uçtan uca test atlanır. CI üçünü de her push ve
PR'da çalıştırır.
