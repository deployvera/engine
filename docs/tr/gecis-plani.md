# Motora geçiş planı (özet)

Ayrıntı ve tablolar: [../migration.md](../migration.md) (İngilizce). Yön: motoru geliştirmeye
devam, geçiş adım adım; **yeni projeler ilk önce motorda** açılır, eski projelere sonra bakılır,
Coolify'daki derleme/yayın geçmişi ve loglar projeyle birlikte taşınır. Üretim sunucusuna
dokunulmaz.

1. **Geçiş kapısı.** Panelin API'sinde (`api`) proje başına `runtime` değeri (`coolify` ya da
   `engine`) tutulur; varsayılanı çevirmek yalnız sonradan açılan projeleri etkiler. Kapı açılmadan
   önce: kapsamlı jetonlar ve denetim kaydı, Postgres TLS, derleme zamanı değişkenleri, isteğe
   bağlı TLS sertifikası, yedek ve geri yükleme provası, kaynak sınırları, panel entegrasyonu, iki
   haftalık iç pilot. Motor önce üretim sunucusunda değil, ayrı bir sunucuda çalışır.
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
5. **Sıra:** 3b jeton+denetim+TLS+gizli değerler (bitti), 3c yalıtım ve kaynak sertleştirme, 3d edge
   ve yedek, 3e ölçüm düzeneği ve güvenlik incelemesi, 3f api entegrasyonu, 3g pilot, 3h envanter,
   3i içe aktarma.

Kurucuya açık sorular: motor hangi sunucuda çalışacak, ayrı derleme sunucusu baştan istenir mi,
içe aktarılan logların saklama süresi ne olsun.
