# Platform motoru: mimari (2026-12-18; kararlar §9'da)

Bu belge Coolify'ın yerini alacak platform motorunun hedef mimarisini, hazır seçeneklerle
karşılaştırmasını ve Coolify'dan parça parça geçiş planını anlatır. **Üretime hiçbir şey
kurulmadı.** §7'deki kararlar 2026-12-17'de kabul edildi ve §9'da kayıtlı.

Dayandığı belgeler: api `docs/ops/MULTI_SERVER.md` (yerleşim birimi = hizmet, `pickServer()`,
`<hex>.edge.apps` CNAME hedefi, taşıma planı, ikinci sunucu eşikleri) ve 2026-12-16 sunucu yükü
ölçümleri.

## 0. Kısaca

- **Neden:** Tek sunucuda (6 çekirdek, 23 GB, ~111 konteyner) Coolify işlemcinin yaklaşık üçte
  birini kendi arka plan işlerine harcıyor. Kök neden dil değil, **sürekli sorgulama**: dakikalık
  `docker ps -a`, ServerCheck işleri, Sentinel, izleyicilerin tam listeleri. Docker 29 + containerd
  snapshotter'da süzgeçsiz bir konteyner listesi 131 konteynerde 11–22 sn sürüyor.
- **İlke:** Hiçbir bileşen Docker'ı ya da başka bir bileşeni döngüyle sorgulamaz. Durum bir kez
  okunur, sonra olaylarla (Docker events, Postgres `LISTEN/NOTIFY`, akış bağlantıları) güncellenir.
- **Şekil:** Sunucu başına Rust ajanı + ayrı derleme sunucusu ve kayıt deposu + sabit IP'li edge +
  tek bir denetleyici (zamanlayıcı). İş kuralları (fiyat, kota, plan) api'de kalır.
- **Hazır mı, kendimiz mi:** Önerim Docker üzerinde **ince, kendi motorumuz**; k3s ciddi bir
  alternatif ve §5'te dürüstçe tartılıyor. Nomad lisans yüzünden elendi.
- **Geçiş:** Coolify kapatılmadan, yan yana. Önce gözlemci ajan, sonra derleme, sonra ikinci
  sunucu motorun ilk düğümü olur, hizmetler tek tek taşınır, en son 1. sunucu boşaltılır.

## 1. Gereksinimler

| Gereksinim | Karşılayan yer |
|---|---|
| Birden fazla sunucu; aynısından ikincisi yakında | §3.1 ajan, §3.5 yerleştirme |
| Sabit IP'li edge ve yük dengeleme | §3.4 |
| Bakımda sunucu boşaltınca (drain) yük diğerlerine geçsin | §4.3 |
| Canlı taşıma: hedefte yeni kopya → sağlık → yönlendirmeyi çevir → eskiyi durdur | §4.2 |
| Durumlu veritabanları için ayrı yol | §4.4 |
| Statik siteler konteynersiz, ortak statik sunucudan | §3.7 |
| Uyutma / scale-to-zero **yok** | Her iş yükü sürekli çalışır; tasarımın hiçbir yeri soğuk başlatmaya dayanmaz |
| Üretim sunucusunda derleme yok | §3.2 |

Bugünden korunan kararlar (MULTI_SERVER.md): **yerleşim birimi hizmettir** (bir hizmetin bütün
uygulama ve DB'leri aynı sunucuda; `dvsvc_<hizmet>` köprü ağı, cgroup dilimi ve `dv-<uuid>` DB
adresleri sunucu içidir). Taşıma da hizmet düzeyindedir.

## 2. Genel görünüm

```mermaid
flowchart LR
  user((Ziyaretçi)) -->|80/443, sabit IP| edge

  subgraph kontrol[Kontrol katmanı]
    api[api<br/>Node: fiyat, kota, plan,<br/>istenen durum]
    pg[(PostgreSQL<br/>engine şeması)]
    ctl[denetleyici<br/>Rust: scheduler crate<br/>uzlaştırma, yerleştirme]
    api -->|istenen durum + NOTIFY| pg
    pg -->|LISTEN| ctl
    ctl -->|gözlenen durum| pg
  end

  subgraph derleme[Derleme sunucusu]
    bk[BuildKit + Railpack<br/>builder crate]
    reg[(Kayıt deposu<br/>OCI)]
    bk -->|push| reg
  end

  subgraph edgeg[Edge, 2 küçük sunucu]
    edge[Caddy + edge-sync<br/>TLS, yönlendirme, statik]
  end

  subgraph n1[Çalışma sunucusu 1..N]
    agent[ajan<br/>agent crate]
    dk[Docker]
    apps[uygulama ve DB<br/>konteynerleri]
    agent -->|events, komut| dk --> apps
  end

  obj[(Nesne deposu<br/>statik paketler, yedek)]

  api -->|derleme işi| ctl
  ctl -->|derle| bk
  bk -->|statik paket| obj
  ctl <-->|gRPC akışı, mTLS, özel ağ| agent
  dk -->|pull| reg
  ctl -->|yönlendirme tablosu akışı| edge
  obj -->|statik eşitleme| edge
  edge -->|özel ağ, host:port| apps
```

Akış yönleri bilerek tek yönlü ve itmeli: ajan durumu **iter**, denetleyici komutu ve
yönlendirme tablosunu **iter**. Kimse kimseyi saniyelik sorgulamaz.

## 3. Bileşenler

### 3.1 Ajan (sunucu başına, Rust)

İlk dilim bu depoda çalışıyor (`crates/agent`): açılışta bir kez konteyner listesi, sonra yalnız
Docker olayları (bollard). Olay süzgeci yalnız durum değiştiren eylemleri ister; sağlık kontrolü
`exec_*` olayları (sunucuda dakikada ~600) ajana hiç gelmez. Akış koparsa liste yeniden alınır:
Docker olayları bellekte sınırlı bir tamponda tutar, kopukluk sırasında kaçanlar geri gelmeyebilir.

Sonraki işler:

- **Bildirim:** JSON satırları yerine denetleyiciye gRPC (tonic) çift yönlü akış, özel ağ + mTLS.
  Bağlantı koparsa ajan yerel durumu korur; çalışan uygulamalar etkilenmez.
- **Komut uygulama:** "şu örneği şu tanımla çalıştır / durdur". Her örnek `deployvera.instance=<id>`
  etiketi taşır; komutlar bu etikete göre **idempotent** (iki kez gelen "çalıştır" ikinci kopya açmaz).
  Bugünkü host betiklerinin işi ajana geçer: `--cgroup-parent` havuzları, `dvsvc_*` ağları, XFS
  proje kotası, çıkış (egress) güvenlik duvarı.
- **Sağlık kontrolü:** Docker `HEALTHCHECK` exec'i yerine ajan konteynerin özel IP'sine HTTP/TCP
  yoklaması yapar (exec başına süreç açma maliyeti yok). Sonuç "hazır/hazır değil" olarak bildirilir;
  edge yalnız hazır örneklere trafik verir.
- **Çöküş döngüsü freni:** 10 dakikada 5'ten çok yeniden başlayan konteyner durdurulur ve bildirilir
  (12-16'da iki konteynerin 2.600 ve 11.000 yeniden başlatması Traefik ve izleyicileri tek başına
  meşgul ediyordu).
- **Ölçüm:** `/proc/pressure`, cgroup `cpu.stat`/`memory.current` doğrudan okunur (Sentinel ve
  Beszel'in konteyner başına `stats` çağrıları yerine). Yerleştirme için boş RAM buradan gelir.

Docker mı, doğrudan containerd mi: **Docker kalsın.** Maliyetin kaynağı dockerd'nin süzgeçsiz
listesi; ajan onu yalnız açılışta çağırıyor. Ağ, cgroup-parent, log sürücüsü ve mevcut betikler
Docker'a göre. containerd'ye geçiş, ajan ölçümleri gerekirse sonra değerlendirilir.

### 3.2 Derleyici (ayrı derleme sunucusu)

- BuildKit (`buildkitd`, rootless) + Railpack ön ucu; Dockerfile'lı projeler doğrudan BuildKit.
  Nixpacks yeni projelerde zaten bırakıldı (api #14, varsayılan Railpack).
- **İki aşamalı ince imaj:** derleme aşaması (araç zinciri, bağımlılık önbelleği) ve çalışma aşaması
  (yalnız çalışma zamanı + çıktı). Çalışma tabanı birkaç sabit imajdır (node, python, distroless);
  düğümlerde önbellekte durduğu için her dağıtımda yalnız uygulama katmanı çekilir.
- Çıktı doğrudan kayıt deposuna gider (`--load` yok). Statik siteler imaj değil, paket üretir (§3.7).
- Derleme önbelleği derleme sunucusunun yerel NVMe diskindedir; düğümlerde derleme yapılmaz.
- `builder` crate'i BuildKit'i gRPC ile sürer, log akışını denetleyiciye taşır, kota ve zaman aşımı
  koyar. BuildKit'in kendisini yeniden yazmıyoruz.

**MULTI_SERVER.md §5'in itirazına yanıt:** orada derleme sunucusu, push + pull süresi 60 sn hedefini
aşar diye önerilmemişti. Ölçülen 74 + 25,6 sn'nin büyük kısmı `--load` ile tam imajın Docker'a
aktarılması; BuildKit doğrudan kayıt deposuna yazınca bu adım yok olur ve yalnız değişen katmanlar
gider (tipik uygulama katmanı 5–50 MB; aynı veri merkezinde 1 Gbit ağda push ve pull birkaç saniye).
Bu bir tahmin: **Aşama 2'de ölçülecek**, 60 sn hedefi kabul ölçütü.

### 3.3 Kayıt deposu

- **Öneri: Zot** (Apache-2.0, CNCF; tek ikili, OCI yerlisi, yerleşik çöp toplama ve tekilleştirme).
  Alternatif: CNCF Distribution (`registry:2`, Apache-2.0; daha yalın, GC'si çevrimdışı).
  Harbor bu ölçek için ağır.
- Derleme sunucusunda, yerel diskte; nesne deposuna gece yedeği. Düğümler yalnız özel ağdan erişir.
- Tek arıza noktası **yalnız yeni dağıtımlar ve taşımalar için**: çalışan uygulamaların imajı
  düğümde durur. Geri alma (rollback) önceki imaj özeti (digest) ile anında yapılır; bugünkü
  `image-reuse` ve `rollback-fast-path` yamalarının işi doğal olarak gelir.

### 3.4 Edge (sabit IP, yük dengeleme)

Edge, ziyaretçinin bağlandığı tek yerdir: TLS'i sonlandırır, alan adına göre sağlıklı örneklere
dağıtır, statik siteleri kendi diskinden sunar. Yönlendirme tablosunu denetleyici **gözlenen**
durumdan üretir (ajanın "hazır" dediği örnekler), istenen durumdan değil (Fly.io'nun dersi).

| | Caddy | Pingora | Traefik (dinamik yapılandırma) |
|---|---|---|---|
| Lisans | Apache-2.0 | Apache-2.0 | MIT |
| Ne | Hazır sunucu, Go | Proxy **kütüphanesi**, Rust | Hazır sunucu, Go; bugün Coolify'ın önünde |
| Yapılandırma | Admin API (JSON) ile canlı itme; sorgulama yok | Kendi kodumuz, tablo bellekte | Dosya sağlayıcı (fsnotify) ya da HTTP sağlayıcı (sorgulama) |
| Müşteri alan adı sertifikası | **On-demand TLS** + izin uç noktası (`on_demand.permission`; eski `ask` alanı kullanımdan kalkıyor): alan adı izinliyse ilk istekte sertifika | ACME'yi kendimiz yazarız | Alan adı yapılandırmada olmalı; sorun değil |
| İki edge arasında sertifika paylaşımı | Var, ama çekirdekte yalnız `file_system` deposu: iki edge ortak bir dosya sistemini paylaşır; Redis/S3/SQL arka uçları üçüncü taraf eklentidir (`xcaddy` ile özel derleme; bakım durumu doğrulanmadı) | Kendimiz | Açık kaynak sürümde yok (HA ACME ücretli sürümde) |
| Statik sunma | `file_server`, iyi | Kendimiz | Yok (ayrı sunucu gerekir) |
| Emek | Az: ince bir `edge-sync` yeterli | Çok: TLS, ACME, HTTP/2-3, log, sınırlama | Az; ama HA sertifika ve statik eksik |
| Başarım | Bu ölçekte fazlasıyla yeterli | En yüksek | Yeterli |

**Öneri: Caddy + Rust `edge-sync`** (edge crate'i). `edge-sync` denetleyiciden yönlendirme tablosu
akışını dinler, Caddy admin API'sine değişikliği uygular, statik paketleri eşitler. İki edge aynı
sertifika deposunu paylaşır. Pingora'ya geçiş, ölçülmüş bir darboğaz olursa düşünülür; tablo
biçimi proxy'den bağımsız tutulduğu için geçiş yalnız edge crate'ini değiştirir.

**Sabit IP ve yedeklilik:** İki küçük edge sunucusu + sağlayıcının taşınabilir (failover) IP'si
(ya da aynı L2 ağında VRRP/keepalived). Barındırma sağlayıcısının bunu destekleyip desteklemediği bilinmiyor; sağlayıcıya özgü kısım bir eklenti arkasındadır (`docs/providers.md`):
**sorulmalı** (§8). Destek yoksa ara çözüm: edge ilk aşamada ikinci sunucuda çalışır, sabit IP o
sunucunundur ve yedekliliği DNS'teki ikinci A kaydı sağlar.

Bugünkü genel IP 1. sunucuya bağlı ve müşterilerin kök alan (apex) A kayıtları ona
işaret ediyor. Bu IP sağlayıcı tarafından edge'e taşınabiliyorsa kimse bir şey yapmaz; taşınamıyorsa
1. sunucu, kök alan kayıtları güncellenene kadar 443'ü SNI ile edge'e aktaran küçük bir L4 aktarıcı
olarak kalır (MULTI_SERVER.md §3'teki "seçici aktarma"nın tersi).

Edge → uygulama trafiği özel ağdan gider: örnek, sunucunun özel IP'sinde ajanın verdiği bir porta
bağlanır (`10.x.y.z:3xxxx`), edge doğrudan oraya yönlendirir. Arada düğüm içi proxy yok.

### 3.5 Yerleştirme ve zamanlayıcı (denetleyici)

- Kural bugünkü `pickServer()` ile aynı: en çok boş RAM, eşitlikte en az uygulama; artı
  **boşaltılan (draining) sunucuya yerleştirme yok**. Kod ikinci sunucuyla yazılacak.
- Birim hizmettir; hizmetin ilk iş yükü sunucuyu seçer, gerisi izler.
- Uzlaştırma döngüsü: istenen durum (api yazar) ile gözlenen durum (ajanlar bildirir) arasındaki
  fark → komut. Döngü saatle değil olayla tetiklenir (`NOTIFY`, ajan olayı); ek olarak dakikada bir
  ucuz bir tam karşılaştırma yalnız bellekteki iki tabloyu karşılaştırır, Docker'a dokunmaz.
- Sunucu arızası: ajan akışı 30 sn sessiz kalırsa sunucu "erişilemez" olur; durumsuz iş yükleri
  başka sunucuda yeniden başlatılır (imaj kayıt deposunda). Durumlu iş yükleri otomatik taşınmaz (§4.4).
- Tek süreç; ileride ikinci bir yedek kopya Postgres danışma kilidiyle (advisory lock) lider seçer.
  Denetleyici dururken çalışan uygulamalar ve edge'in son tablosu etkilenmez; yalnız dağıtım durur.

### 3.6 Kontrol katmanı: api ile nasıl birleşir (şema sözleşmesi)

| | A: Hepsi api'de (Node) | B: Ayrı Rust servis, kendi DB'si ve API'si | **C: Belgelenmiş Postgres şema sözleşmesi, ayrı Rust denetleyici (karar)** |
|---|---|---|---|
| Nasıl | Uzlaştırma, ajan bağlantıları api içinde | api, bugün Coolify'ı çağırdığı gibi motor API'sini çağırır | api `engine` şemasına istenen durumu kendi işleminde yazar + `NOTIFY`; Rust denetleyici uzlaştırır, gözleneni yazar |
| Doğruluk kaynağı | Tek | **İki** (iş durumu api'de, çalışma durumu motorda) | Tek DB, tablo başına tek yazan |
| Artı | Yeni dağıtım birimi yok | Temiz ürün sınırı | İş kuralı Node'da kalır; uzun ömürlü döngüler Rust'ta; API sözleşmesi yerine şema sözleşmesi |
| Eksi | api her dağıtımda yeniden başlar, döngü kesilir; api'yi bugün Coolify dağıtıyor (yerine geçeceği şeye bağımlı) | api ↔ Coolify arasında bugün yaşanan durum kayması sorununun aynısı | Şema iki depoda ortak; göçler (migration) api'de kalmalı |

**Karar C (2026-12-18'de açık kaynak yönüne göre güncellendi).** Ortak Postgres api'ye bağlı bir ayrıntı değil, **belgelenmiş ve sürümlü bir şema sözleşmesidir** (`docs/schema.md`, `crates/contract`): istenen durum (`nodes`, `workloads`) bir istemci tarafından yazılır, gözlenen durum (`instances`) ajanlar ve denetleyici tarafından. Böylece motor api olmadan tek başına çalışır; api yalnız bir istemcidir. Aşağıdaki anlatımda "api" bu istemciyi simgeler.

api "ne olmalı"yı (plan, kota, imaj özeti, alan adları) faturalama ile aynı işlemde
yazar; motor "olmasını sağlar". Tablo sahipliği:

| Tablo | Yazan | Okuyan |
|---|---|---|
| `engine.nodes` (sunucu, kapasite, draining) | operatör / api | denetleyici |
| `engine.workloads` (istenen: imaj, kaynak, env başvurusu, sağlık, kopya, sunucu) | api | denetleyici |
| `engine.instances` (gözlenen: hangi sunucuda, durum, hazır mı) | denetleyici | api, panel |
| `engine.routes` (alan adı → hazır örnekler) | denetleyici | edge-sync, api |

Gizli değerler (env) tabloda düz durmaz; api'nin mevcut şifreli saklama düzeni kullanılır,
ajan çalıştırma anında denetleyiciden alır.

Not (rust-anything): Referans gösterilen yaklaşım, mevcut bir uygulamayı parça parça Rust'a
taşıyıp her adımda eskisiyle karşılaştırmak. Motor sıfırdan yazıldığı için gerekmiyor; ileride
api'nin kendisi Rust'a taşınmak istenirse C'deki şema sınırı bunu parça parça yapmaya uygun.

### 3.7 Statik siteler (konteynersiz)

```mermaid
sequenceDiagram
  participant B as Derleyici
  participant O as Nesne deposu
  participant C as Denetleyici
  participant E as Edge (x2)
  B->>O: static/<site>/<derleme>.tar.zst + özet
  B->>C: derleme bitti
  C->>E: yönlendirme tablosu: site → <derleme>
  E->>O: paketi indir, özeti doğrula
  E->>E: /srv/static/<site>/<derleme>'ye aç, current bağını atomik çevir
  E-->>C: hazır
```

- Konteyner, port, sağlık kontrolü yok; iki edge de diskinden sunar. Sunucu boşaltma statik siteleri
  hiç etkilemez. Geri alma = bağı önceki derlemeye çevirmek.
- SPA yönlendirme, başlıklar ve önbellek süreleri site yapılandırmasından Caddy yoluna yazılır.
- Disk: bugünkü statik sitelerin toplamı edge diskine sığar; site başına son 2 derleme tutulur.

## 4. Akışlar

### 4.1 Dağıtım

```mermaid
sequenceDiagram
  participant H as api
  participant C as Denetleyici
  participant B as Derleyici
  participant R as Kayıt deposu
  participant A as Ajan (hedef sunucu)
  participant E as Edge
  H->>C: workload v2 (commit) [NOTIFY]
  C->>B: derle
  B->>R: push imaj@sha256
  C->>A: örnek v2 çalıştır
  A->>R: pull (yalnız değişen katman)
  A->>A: başlat, yokla
  A-->>C: v2 hazır
  C->>E: rota: v1+v2 → v2
  E-->>C: uygulandı
  C->>A: 30 sn bağlantı boşaltma, sonra v1 durdur
```

Sıfır kesinti, ek kopya yalnız geçiş anında. v2 sağlık kontrolünü geçemezse rota hiç değişmez, v1
çalışmaya devam eder ve hata panelde görünür.

### 4.2 Canlı taşıma (durumsuz iş yükü, sunucular arası)

Dağıtımın aynısı, tek farkla: v2 aynı imajla **başka sunucuda** açılır. Sıra kesin:
hedefte yeni kopya → sağlık → yönlendirmeyi çevir → eskiyi durdur. Birim hizmet olduğu için
hizmetin bütün iş yükleri birlikte taşınır (önce DB, §4.4).

Yazılabilir volume'u olan uygulamalar: iki aşamalı rsync (çalışırken ön kopya, sonra kısa durdurma
ve son fark). Bu uygulamalarda **kısa bir kesinti kaçınılmaz**; süre volume'daki değişikliğe bağlı.
Panelde önceden duyurulur.

### 4.3 Sunucu boşaltma (drain)

1. Sunucu `draining` işaretlenir: yeni yerleştirme yok.
2. Her hizmet için §4.2 akışı, aynı anda en çok N hizmet (başlangıç 4), yerleştirme kuralıyla hedef seçilir.
3. Durumlu hizmetler §4.4 yoluna girer ya da operatör onayı bekler.
4. Sunucu boşalınca ajan "boş" bildirir; bakım yapılabilir.

"Anında" konusunda dürüst not: uyutma olmadığı ve iş yükleri tek kopya çalıştığı için yük
**kesintisiz** ama **sırayla** geçer. Hizmet başına pull + başlatma + sağlık tipik 5–30 sn; 100
hizmet, 4 paralel ile kabaca 10 dakika. Gerçekten anında geçiş için iş yükünün diğer sunucuda zaten
çalışan ikinci kopyası olmalı: bu RAM'i ikiye katlar, ancak ücretli bir "yüksek erişilebilirlik"
seçeneği olarak sunulabilir (§7, karar 7).

### 4.4 Durumlu veritabanları

DB'ler hiçbir zaman "kapat, kopyala, aç" ile taşınmaz (gerekmedikçe). Önce hedefte **kopya**
(replica) kurulur, yetişince roller değişir:

| Motor | Yol | Yazma kesintisi |
|---|---|---|
| PostgreSQL | `pg_basebackup` + akış replikasyonu → yetişince yazmayı durdur, terfi | saniyeler |
| MySQL / MariaDB | GTID ile replika → terfi | saniyeler |
| Redis / Valkey | `REPLICAOF` → terfi | saniyeler |
| MongoDB | Replica set'e üye ekle → birincil yap → eskiyi çıkar | saniyeler |
| Diğerleri | Döküm / geri yükleme, bakım penceresiyle | dakikalar |

Sıra: DB kopyası hedefte → yetişti → uygulamalar hedefte aday olarak açılır, hedef DB'yi gösterir →
yazma durdurulur, DB terfi eder → rota çevrilir → kaynakta her şey durdurulur, 24 saat silinmeden
tutulur (MULTI_SERVER.md §4 ile aynı güvenlik payı). Otomatik arıza durumunda DB taşınmaz:
yedekten geri dönüş ya da operatör kararı.

## 5. Kendimiz mi yazalım, hazırını mı alalım

| | Lisans | Ne verir | Bize maliyeti / riski | Sonuç |
|---|---|---|---|---|
| Kubernetes (kubeadm) | Apache-2.0 | Her şey | etcd, kontrol düzlemi, ağ eklentisi; tek kişilik ekip için ağır | Hayır |
| **k3s** | Apache-2.0 | Zamanlayıcı, `kubectl drain`, kademeli güncelleme, hazır olma yoklaması, Ingress, NetworkPolicy (gömülü), tek ikili | Aşağıda | **Ciddi aday** |
| Nomad | **BSL 1.1** (1.6'dan beri; HashiCorp artık IBM'in) | Docker sürücüsü, drain, basit zamanlayıcı; teknik olarak iyi uyum | "Rakip barındırma ürünü" kısıtı bir PaaS için hukuken belirsiz; yaygın bir açık kaynak çatalı yok | Hayır (lisans) |
| Docker Swarm | Apache-2.0 (Moby) | Çok sunucu, `node update --availability drain`, overlay ağ | Drain tek kopyada önce durdurur sonra başlatır: kesinti; overlay ağ ve gelecek belirsiz | Hayır |
| Dokploy | Apache-2.0 + `/proprietary` dizini ayrı lisans | Coolify benzeri panel, Swarm ile çok sunucu | Bir paneli başka bir panelle değiştirmek; kısıtlar yine onların | Hayır |
| CapRover | Apache-2.0 | Swarm + nginx, tek panel | Aynı sınıf; geliştirme yavaş | Hayır |
| Kamal (+ kamal-proxy) | MIT | SSH ile dağıtım, kamal-proxy ile kesintisiz geçiş | Zamanlayıcı ve kontrol katmanı yok | Fikir kaynağı (geçiş deseni) |
| Fly.io mimarisi | Hizmet kapalı; Corrosion Apache-2.0 | Sunucu başına sahip ajan (flyd), dağıtık durum (Corrosion), Rust proxy | Kopyalanacak ürün değil | **Mimari örnek:** ajan kendi sunucusunun sahibidir; rota gözlenenden üretilir |
| Coolify (bugün) | Apache-2.0 | Panel, derleme, Traefik | PHP iş kuyruğu ve sürekli sorgulama | Çıkıyoruz |
| **Kendi ince motorumuz** | Bizim | Tam ihtiyacımız kadar; mevcut host araçları korunur | Uzlaştırma, drain, kademeli geçiş kodunu biz yazar ve test ederiz | **Öneri (şimdilik)** |

### k3s'ye dürüst bakış

**k3s'nin açıkça kazandığı yerler:** drain, kademeli güncelleme, hazır olma yoklaması ve yeniden
zamanlama yıllardır sahada denenmiş; bunları biz yazarsak hata yapacağımız yerler tam da bunlar.
Kontrol düzleminin yedekliliği (gömülü etcd ile 3 sunucu) hazır gelir. Ekosistem (cert-manager,
operatörler, CloudNativePG gibi DB operatörleri) büyük.

**Bize maliyeti:**

- Düğüm başına varsayılan **110 pod** sınırı; 1. sunucu bugün ~111 konteyner taşıyor. Sınır
  yükseltilebilir ama kubelet + containerd + flannel + kube-router düğüm başına birkaç yüz MB ve
  sürekli bir döngü maliyeti ekler. Kubelet de konteyner durumunu varsayılan olarak saniyelik
  yeniden listeleyerek izler (olay tabanlı PLEG hâlâ varsayılan kapalı): kaçtığımız deseni tersine
  getirir; containerd'de bu liste dockerd'ninkinden ucuzdur ama ölçülmeden bilinmez.
- Bugünkü host araçlarımızın hepsi yeniden yazılır: cgroup havuzları → ResourceQuota/LimitRange,
  XFS proje kotası → local-path sağlayıcısında kota yok (Longhorn/OpenEBS LVM gerekir), `dvsvc_*`
  ağları → NetworkPolicy, egress güvenlik duvarı, statik hızlı yol, imaj yeniden kullanımı.
- Coolify ile yan yana çalışmak kolay değil: k3s kendi containerd'sini ister; 1. sunucuda ancak
  boşaltıldıktan sonra kurulabilir.
- Tek operatörlü bir ekipte arıza ayıklama yüzeyi (CNI, kube-proxy/iptables, kubelet, etcd/kine)
  bizim yazacağımız birkaç bin satırdan geniştir.

**Önerim:** 2–5 sunucu ve hizmet düzeyinde yerleşim için ince motor yeterli ve mevcut araçları
koruyor. Tasarım Kubernetes kavramlarıyla aynı (istenen/gözlenen durum, uzlaştırma, hazır olma),
yani k3s'e geçiş gerekirse kavramlar kaybolmaz. **Karar noktası:** 8+ sunucu, yedekli kontrol
katmanı zorunluluğu ya da drain/geçiş kodunda tekrarlayan hatalar olursa k3s yeniden değerlendirilir.

## 6. Coolify'dan geçiş (yan yana, parça parça)

```mermaid
flowchart TB
  a0[A0 · Bu aşama<br/>depo, belge, iskelet<br/>üretime kurulum yok]
  a1[A1 · Gözlemci ajan<br/>1. sunucuda salt okunur<br/>Docker olayları → api]
  a2[A2 · Derleme sunucusu + kayıt deposu<br/>60 sn hedefi ölçülür]
  a3[A3 · 2. sunucu motorun ilk düğümü<br/>Coolify'a eklenmez; edge + statik siteler]
  a4[A4 · Hizmetler tek tek taşınır<br/>iç hizmetler → yeni müşteriler → mevcutlar]
  a5[A5 · 1. sunucu boşaltılır<br/>motor düğümü olarak yeniden kurulur, Coolify kapanır]
  a0 --> a1 --> a2 --> a3 --> a4 --> a5
```

| Aşama | Ne yapılır | Coolify ile yan yana | Geri dönüş | Kaba süre |
|---|---|---|---|---|
| A1 | Ajan 1. sunucuda yalnız dinler, olayları api'ye yazar. Bizim izleyicilerin tam liste çağrıları bunu okumaya geçer | Coolify hiç etkilenmez | `systemctl stop` | 1 hafta |
| A2 | Ayrı derleme sunucusu: BuildKit + Railpack + Zot. İç bir projeyle derle, push, ölç | Coolify kendi uygulamalarını derlemeye devam eder | Sunucuyu kapat | 2–3 hafta |
| A3 | 2. sunucu motor düğümü (Coolify'a **eklenmez**). Denetleyici + `engine` şeması. api'de iş yükü başına `runtime = coolify \| engine` ve sürücü arayüzü. Edge (Caddy) kurulur; statik siteler ilk taşınanlar | Giriş hâlâ 1. sunucunun Traefik'i: motor alan adları dosya sağlayıcıyla SNI passthrough ile edge'e aktarılır (MULTI_SERVER.md §3'teki aktarma rotası) | Rotayı sil, `runtime = coolify` | 3–4 hafta |
| A4 | Taşıma aracı: Coolify uygulamasını aynı commit'ten motorda derle → hedefte aç → sağlık → rota → Coolify'dakini durdur (24 sa tut). DB'ler §4.4 | Her hizmet tek başına; ikisi de aynı anda çalışır durumda | Rotayı geri çevir, Coolify uygulamasını başlat | 2–3 hafta + taşıma takvimi |
| A5 | Edge sabit IP'yi devralır; 1. sunucu boşaltılır, motor düğümü olarak kurulur. Coolify ve Traefik kapanır | Sona erer | 1. sunucu boşaltılana kadar Coolify durur ama silinmez | 1–2 hafta |

Taşıma sırası: iç hizmetler (DeployVera'nın kendi araçları) → statik siteler → yeni müşteri
hizmetleri (yerleştirme 2. sunucuyu gösterir) → mevcut müşteriler, küçükten büyüğe. Her adım
kendi başına geri alınabilir; hiçbir aşama bir sonrakine bağlanmadan bırakılabilir.

## 7. Açık kararlar (kurucu)

| # | Karar | Seçenekler | Öneri |
|---|---|---|---|
| 1 | Kontrol katmanının dili ve sınırı | A: hepsi api'de (Node) · B: ayrı Rust servis + kendi DB · C: ortak Postgres, ayrı Rust denetleyici | **C** (§3.6) |
| 2 | Altta k3s | Hayır, Docker üzerinde ince motor · Evet, k3s + kendi denetleyicimiz | **Hayır, şimdilik**; 8+ sunucuda yeniden bak (§5) |
| 3 | Edge yazılımı | Caddy · Pingora · Traefik | **Caddy + Rust edge-sync** (§3.4) |
| 4 | Edge yeri ve sabit IP | 2 küçük edge + taşınabilir IP · Edge 2. sunucuda başlar · Cloudflare (şimdilik değil) | **2 küçük edge + taşınabilir IP**, sağlayıcı destekliyorsa |
| 5 | Kayıt deposu | Zot · Distribution | **Zot** (§3.3) |
| 6 | Sunucular arası ağ | Sağlayıcı özel ağı (VLAN) · WireGuard · Tailscale | **Özel VLAN**, yoksa çekirdek WireGuard (Tailscale'in kullanıcı alanı yükü edge trafiği için fazla) |
| 7 | Drain'de "anında" geçiş | Tek kopya, sıralı kesintisiz taşıma · İkinci kopya (RAM ×2) | **Tek kopya varsayılan**; ikinci kopya ücretli seçenek |

## 8. Bilinmeyenler ve sağlayıcıya sorulacaklar

- Barındırma sağlayıcısı: taşınabilir (failover) IP var mı; bugünkü genel IP başka bir sunucuya taşınabilir mi;
  sunucular arası özel ağ (VLAN) ve hızı; aynı veri merkezinde küçük sunucu fiyatı.
- DNS: bugünkü sağlayıcının API'si yok. Sabit IP'li edge ile joker `*.apps` tek IP'yi gösterdiği için
  uygulama başına kayıt gerekmez; yine de kök alan geçişinde API'li bir DNS işi kolaylaştırır.
- Derleme sunucusuyla 60 sn hedefi: A2'de ölçülecek.
- Kubelet ve containerd'nin 110+ konteynerli düğümdeki gerçek maliyeti: k3s yeniden gündeme gelirse
  ayrı bir makinede ölçülmeli.

## 9. Kararlar (ADR)

Her karar kurucu tarafından 2026-12-17'de onaylandı; yeni yönler 2026-12-18'de eklendi.

| # | Karar | Gerekçe (kısa) |
|---|---|---|
| 1 | **Kontrol katmanı: ortak Postgres, ayrı Rust denetleyici.** Postgres, api'ye bağlı değil, belgelenmiş sürümlü bir **şema sözleşmesi** (`docs/schema.md`). api yalnız bir istemcidir | Tek doğruluk kaynağı; iş kuralı Node'da kalır; uzun ömürlü döngüler Rust'ta; motor tek başına çalışır |
| 2 | **Altta k3s yok**, Docker üzerinde ince motor. 8+ sunucuda yeniden değerlendirilir | 110 pod sınırı, host araçlarının yeniden yazımı, kubelet yeniden listeleme döngüsü (§5) |
| 3 | **Edge: Caddy + Rust eşitleyici** | On-demand TLS, edge'ler arası sertifika paylaşımı, `file_server`; az emek |
| 4 | **İki küçük edge sunucusu + taşınabilir IP** | Sabit IP ve edge yedekliliği; sağlayıcı desteği bir eklenti arkasında |
| 5 | **Kayıt deposu: Zot** | Apache-2.0, OCI yerlisi, yerleşik GC |
| 6 | **Sunucular arası ağ: varsayılan WireGuard**; sağlayıcı VLAN'ı varsa eklenti olarak | Sağlayıcıdan bağımsız varsayılan |
| 7 | **Drain: tek kopya, sırayla kesintisiz taşıma**; ikinci kopya ileride ücretli seçenek | RAM'i ikiye katlamadan kesintisiz bakım |
| 8 | **Açık kaynak olmaya hazır yazılır**: kodda sır, alan adı, IP, müşteri bilgisi yok (hepsi yapılandırma/ortam değişkeninden; örnek değerler yalnız `examples/` altında ve belge-örnek adreslerle); kod, yorum ve README İngilizce; Türkçe belgeler `docs/tr/` | Sonradan temizlemek yerine baştan doğru |
| 9 | **Lisans: FSL-1.1-ALv2** (2026-12-22; önceki karar AGPL-3.0-only, 2026-12-18). Kaynak okunabilir, çalıştırılabilir ve değiştirilebilir; rakip ticari ürün ya da hizmet olarak sunulamaz. Her sürüm yayımlandıktan iki yıl sonra Apache-2.0 olur. Bağımlılık lisansları CI'da `cargo deny` ile denetlenir | AGPL rakibin motoru satmasına izin verir, yalnız değişikliklerini paylaşmasını ister. Kurucu, kodun açık olmasını ama rakip hizmet olarak kullanılmamasını istedi |
| 10 | **Sağlayıcıya özgü şeyler** (taşınabilir IP, VLAN, DNS API'si) eklenti arayüzü arkasında; çekirdek bunlara bağımlı değil (`docs/providers.md`) | Başka kullanıcılar kendi sağlayıcısını yazabilsin |

Bilinen kısayol: Postgres bağlantısı şimdilik TLS'siz (özel ağ / WireGuard üzerinde kullanılmalı); TLS desteği Aşama 3'te.

Not (2026-12-18, `docs/prior-art.md` bulgusu): ADR 3'teki "iki edge arasında sertifika paylaşımı açık kaynakta var" ifadesi
yalnız paylaşımlı dosya sistemi için doğrudur. Her yapılandırma değişikliği Caddy'de tüm yapılandırmayı yeniden hazırlar; bu
yüzden edge `NOTIFY` yığınlarını tek bir tam `POST /load` olarak göndermeye devam eder ve gerçek rota sayısıyla yeniden
yükleme süresi Aşama 3'te ölçülür.
