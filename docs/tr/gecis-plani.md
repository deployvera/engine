# Motora geçiş planı (özet)

Ayrıntı ve tablolar: [../migration.md](../migration.md) (İngilizce). Yön: motoru geliştirmeye
devam, geçiş adım adım; **yeni projeler ilk önce motorda** açılır, eski projelere sonra bakılır,
Coolify'daki derleme/yayın geçmişi ve loglar projeyle birlikte taşınır. Üretim sunucusuna
dokunulmaz.

1. **Geçiş kapısı.** Panelin API'sinde (`host-api`) proje başına `runtime` değeri (`coolify` ya da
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
4. **Sıra:** 3b jeton+denetim+TLS+gizli değerler, 3c edge ve yedek, 3d host-api entegrasyonu, 3e
   pilot, 3f envanter, 3g içe aktarma.

Kurucuya açık sorular: motor hangi sunucuda çalışacak, ayrı derleme sunucusu baştan istenir mi,
içe aktarılan logların saklama süresi ne olsun.
