# Motora geçiş planı (özet)

Ayrıntı ve tablolar: [../migration.md](../migration.md) (İngilizce). Yön: motoru geliştirmeye
devam, geçiş adım adım; **yeni projeler ilk önce motorda** açılır, eski projelere sonra bakılır,
Coolify'daki derleme/yayın geçmişi ve loglar projeyle birlikte taşınır. Üretim sunucusuna
dokunulmaz.

1. **Geçiş kapısı.** Panelin API'sinde (`api`) proje başına `runtime` değeri (`coolify` ya da
   `engine`) tutulur; varsayılanı çevirmek yalnız sonradan açılan projeleri etkiler. Kapı açılmadan
   önce: kapsamlı jetonlar ve denetim kaydı, Postgres TLS, derleme zamanı değişkenleri, isteğe
   bağlı TLS sertifikası, yedek ve geri yükleme provası, kaynak sınırları, panel entegrasyonu, iki
   haftalık iç pilot. Karar, 2026-12-20: motor şimdilik aynı sunucuda çalışır; ayrı sunucu (derleme için ya da tümü için) ileride gelebilir. Bu yüzden motor cgroup sınırları ve düşük öncelikle çalışır, derlemeler kendi kaynak sınırlı BuildKit'inde koşar, komşu uygulamalar etkilenmez ([operations.md](../operations.md)). Taşınan eski loglar 30 gün sıcak (sorgulanabilir) tutulur, sonra sıkıştırılmış (zstd) kalıcı soğuk arşive gider; arşiv site dışı yedek hedefinde durur ve istek üzerine geri getirilir.
2. **Geri dönüş.** Varsayılanı `coolify`'a geri çevirmek yeni projeleri durdurur; tek bir projeyi
   geri almak için aynı git kaynağıyla Coolify'da yeniden kurulur, alan adı (düşük TTL) geri
   çevrilir. Veritabanları ve kalıcı disk gerektiren her şey motorda yedek ve disk gelene kadar
   Coolify'da kalır.
3. **Log ve geçmiş taşıma.** Önce yedeğin geri yüklenmiş kopyasında salt okunur envanter (tablo
   boyutları, log sütunları). Sonra: geçmişin yapısı (durum, commit, zaman) hep alınır, loglar
   sürüm başına 2 MiB sınırıyla, fazlası ve taşınmayacak projelerin geçmişi sıkıştırılıp arşive.
   `engine-import` canlı Coolify'a bağlanmaz, bir döküm dosyasından okur; her proje kendi taşındığı
   anda, gizli değer taraması yapılarak, tekrar çalıştırılabilir biçimde aktarılır.
4. **Ölçülebilir kapı şartları.** (a) Hız: aynı örnek projelerle (statik, Node, Python, Dockerfile)
   Coolify'a karşı ilk derleme, önbellekli derleme, yayın süresi, boştaki bellek ve işlemci
   ölçülür; motor hiçbir kalemde Coolify'dan yavaş değilse kapı açılır
   ([bench.md](../bench.md); henüz ölçülmedi). (b) Kaynak bütçesi: motor süreçleri boşta toplam en çok
   30 MB (hedef, ölçülecek), CI'da %10'dan fazla gerileme derlemeyi düşürür; uygulama başına ek süreç
   sıfır; log, imaj ve derleme önbelleği varsayılan olarak sınırlı ([roadmap.md](../roadmap.md),
   "Resource budget"). (c) Güvenlik incelemesi: kiracı yalıtımı, derleme kum havuzu, gizli değerler,
   jeton kapsamları ([security-review.md](../security-review.md)); `cargo audit` ve `cargo deny` CI'da.
   Bugün bilinen açıklar: kapsayıcılar ortak ağda, derleme araçları denetleyicinin ortamını
   devralıyor, eski imajlar ve derleme önbelleği hiç temizlenmiyor.
5. **Sıra:** 3b jeton+denetim+TLS+gizli değerler (bitti), 3c yalıtım ve kaynak sertleştirme (bitti), 3d edge
   ve yedek (bitti: istek üzerine TLS izin ucu, yeniden yükleme ölçümü, yedek ve geri yükleme provası, `/v1/status`), 3e ölçüm düzeneği ve güvenlik incelemesi, 3f api entegrasyonu, 3g pilot, 3h envanter,
   3i içe aktarma.

Kurucunun cevapları (2026-12-20): aynı sunucu; şimdilik ayrı derleme sunucusu yok ama derleyici tek çağrının arkasında, sonradan taşınabilir; taşınan loglar 30 gün sıcak, sonra kalıcı soğuk arşiv. Açık kalan: arşivin dosya düzeni ve geri getirme komutu (3i'de belirlenecek).

## Yön güncellemesi (2026-12-20)

Önceki "yeni projeler önce motorda" planı yerine şu sıra geçerli (ayrıntı: [../migration.md](../migration.md)):

1. Motor tamamlanır ve ölçülür (3e), sonra `api` bayrağı (3f), gölge derlemeler (3g), yalnız VPN'den
   erişilen yönetim arayüzü (3h) ve ücretsiz uygulamalar için uyku (3i) yapılır.
2. **Gölge derleme:** Coolify'ın yaptığı her yeni derlemeyi motor da yalnız derler, trafik yok,
   müşteriye etkisi yok. Sonuçlar karşılaştırılır.
3. Denemeler ve testler sorunsuzsa **her şey** (projeler, uygulamalar, ortam değişkenleri ve gizliler,
   alan adları, yayın geçmişi, loglar, veritabanları ve yedekleri) motora taşınır, sonra Coolify
   durdurulur. Kuru çalıştırma, doğrulama sayıları ve geri dönüş yolu, geçişten önce planda yazılıdır.
4. Hedef tek doğruluk kaynağı: iş yükü, alan adı, değişken ve sürüm için motor veritabanı yetkilidir;
   platform veritabanı müşteri, plan ve faturayı tutar.

Üretim sunucusuna ya da müşteri verisine dokunan her aşama (gölge derlemeyi başlatmak, her geçiş,
veritabanı taşımaları, Coolify'ı durdurmak) işletmecinin açık onayını bekler.


## Elle içe aktarma (sözleşme 12)

Yönetim arayüzündeki **İçe aktar** sayfası (`/import`, ayrıntı: [../admin-ui.md](../admin-ui.md)) Coolify
uygulama tanımlarını motorda iş yükü olarak kopyalar: önce kuru çalıştırma, sonra `write` kapsamlı
jeton, CSRF ve yazılı onay (`import N`) ile içe aktarma. Oluşan iş yükü 0 kopya ve alan adsız durur
(alan adları geçişe kadar Coolify'da kalır), ortam değişkenlerinin yalnız adları kaydedilir, değerleri
kopyalanmaz. Coolify'da hiçbir şey değişmez, zamanlanmış ya da otomatik bir iş yoktur. Veritabanları
ve Coolify servisleri henüz desteklenmez (nedeni sayfada yazar).
