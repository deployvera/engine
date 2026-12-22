# Önceki çalışmalardan yararlanma (özet)

Ayrıntılı, tablolu İngilizce belge: [../prior-art.md](../prior-art.md). Yol haritası: [../roadmap.md](../roadmap.md).
Yönetim API'si ve konsol tasarımı: [../management-api.md](../management-api.md).

## Lisans kuralı

- FSL-1.1-ALv2 lisanslı projeye MIT, Apache-2.0, BSD ve ISC kodu alınabilir; her parça için dosya başında
  `// Adapted from <proje> <yol> (<lisans>)` yorumu ve `NOTICE` kaydı gerekir. MPL-2.0 yalnız değiştirilmemiş bağımlılık olarak.
- BSL, SSPL, kaynak-erişilebilir ve ticari kodundan hiçbir şey alınmaz: Nomad (BSL-1.1) ve Dokploy'un
  `proprietary` dizinleri (41 yol: SSO, SCIM, denetim günlüğü, özel roller, whitelabel, lisans anahtarı).
  Dokploy'un `enterprise.ts` dosyaları da ücretli lisans sunucusuna bağlıdır; dokunulmaz.
- Şu an depoya üçüncü taraf kodu **alınmadı**; `NOTICE` boş iskelet.

## Her projeden ne çıkıyor

| Proje | Lisans | Alınacak / uyarlanacak | Yalnız fikir | Alınmayacak |
|---|---|---|---|---|
| kamal-proxy | MIT | **Sağlık kapılı geçiş durum makinesi** (`target.go`, `health_check.go`, `load_balancer.go`): ekleniyor → sağlıklı → boşaltılıyor; sağlıklı olmazsa eskisi kalır | duraklat/devam, yüzdeli kanarya | Tek sunucu, bellekte, kümeleme yok |
| Kamal | MIT | yok (Ruby, SSH dizgisi) | yavaş yavaş dağıtım (`limit`/`wait`), rollback = eski sürümü yeniden başlatmak | süresiz kilit (bayatlıyor) |
| Railpack | MIT | İkili olarak çağır: `railpack prepare` + BuildKit ön ucu; plan JSON'u serde ile modelle | — | Planlayıcıyı yeniden yazmak; sürümler birlikte sabitlenmeli (0.x) |
| Caddy | Apache-2.0 | Admin API ile kullanılır (kod kopyalanmaz) | `@id` ile adresleme, Etag/If-Match | Her değişiklik tüm yapılandırmayı yeniden hazırlar; sertifika paylaşımı yalnız ortak dosya sistemiyle |
| Traefik | MIT | yok | olay tabanlı Docker sağlayıcısı | Açık kaynakta Let's Encrypt çoklu örnekte paylaşılamaz |
| Coolify | Apache-2.0 | Bekleme bütçesi formülü, kaynak limiti eşlemesi, Railpack komut biçimi (küçük, fikirle uyarlama) | etiket tabanlı yönlendirme, yapılandırma farkı, ön izleme dağıtımları | **Sürekli sorgulama** (`ServerManagerJob`), **durum kayması** (`PushServerUpdateJob`), **DB+Redis derleme kuyruğu**, 395 KB'lık tek dağıtım işi |
| Dokploy | Apache-2.0 (proprietary hariç) | — | **Yapılandırma anlık görüntüsüyle rollback**, sunucu başına bellek içi FIFO kuyruğu, yeniden başlatma güvenli hacim yedeği, imzalı bir saatlik sunucu bağlama jetonu, gelen portu olmayan metrik ajanı | Swarm bağımlılığı, `proprietary` ve `enterprise` kodu |
| CapRover | Apache-2.0 | — | kuyruktaki derlemeyi yenisiyle değiştirme, `ClusterSsh` sertleştirme bayrakları | `pro` kodu, global seri kuyruk, certbot webroot |
| Kubernetes / k3s | Apache-2.0 | — (kod değil) | **Seviye tetiklemeli uzlaştırma**, iş kuyruğu + geri çekilme, `generation`/`observedGeneration`, finalizer, `maxSurge`/`maxUnavailable`, cordon + drain + kesinti bütçesi | k3s ya da kube bağımlılığı |
| Fly.io | Apache-2.0 / kapalı | — | düğüm başına kalıcı niyet günlüğü, kiralamalar (lease), cordon + "kaydetmeden başlat" ile mavi-yeşil | corrosion (CRDT ağı bu ölçek için fazla); flyd ve fly-proxy kapalı |
| Nomad | **BSL-1.1** | **Hiçbir şey** | değerlendirme → plan → uygula (kapasite yeniden kontrolüyle), iki aşamalı yerleştirme, süreli drain | Tüm kod |
| Bollard | Apache-2.0 | Bağımlılık olarak kullanılıyor | — | exec çıktısı sessizce kesilebilir, zaman aşımı güvenilmez: sarmalanmalı |

## En değerli 5 parça ve alınacakları aşama

1. **Uzlaştırma deseni** (Kubernetes): seviye tetiklemeli döngü, tekrarsız iş kuyruğu + geri çekilme, `generation`/`observed_generation`, finalizer. **Aşama 3**, denetleyici.
2. **Sağlık kapılı sıfır kesintili geçiş** (kamal-proxy durum makinesi, MIT, taşınır; Coolify bekleme bütçesi formülü). **Aşama 3**, agent komutları.
3. **Railpack çağrısı** (`prepare` → `buildx`/`buildctl` + `railpack-frontend`, plan JSON'u). **Aşama 4**, derleyici.
4. **Yapılandırmalı rollback + sunucu başına kuyruk** (Dokploy fikri, CapRover "yenisi eskisini değiştirir"). **Aşama 4**.
5. **Caddy sağlamlaştırma**: tek tam `POST /load` + `on_demand.permission` uç noktası (Postgres destekli) + ortak sertifika deposu + yeniden yükleme süresi ölçümü. **Aşama 3**.

## Düzeltilen varsayımlar

- Caddy'de edge'ler arası sertifika paylaşımı çekirdekte yalnız ortak dosya sistemiyle çalışır (ADR 3'e not düşüldü).
- Caddy'de tek rota güncellemesi yoktur: her değişiklik tüm yapılandırmayı yeniden hazırlar.
- `shipyard-rs/shipyard` diye bir proje yok. Rust'ta "ajanlı, Postgres durumlu Docker orkestratörü" olgun bir örnek bulunamadı; tasarım riski bizde.
- Ölçülmeyenler: Caddy'nin binlerce rotada yeniden yükleme süresi, Bollard sorunlarının 0.22'deki durumu, adı geçen markaların kullanım koşulları.

## Yönetim konsolu

Coolify arayüzünün iyi yanları (uygulama başına genel ayarlar, ortam değişkenleri, sağlık kontrolü, kaynak limitleri,
depolama ve yedekler, sunucu seçimi, dağıtım geçmişi ve rollback, canlı log, terminal) ve her birinin motor API'sindeki
karşılığı [management-api.md](../management-api.md) içinde. Fark: konsol istenen durumun yanında **gözlenen** durumu da gösterir.
