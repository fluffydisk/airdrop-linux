# Rust geçişi

Hedef, Airdrop Linux'un masaüstü uygulamasını, yerel servisini, web istemcisini, komut satırını ve dağıtım araçlarının proje kodunu Rust ile yeniden yazmak. İlk parça, mevcut paylaşım dizinini okuyup dosyaları güvenli biçimde yayımlayan `airdrop-workspace` kütüphanesi ve komut satırı aracı.

## İlk parçayı çalıştırma

Linux'ta derleme için `pkg-config` ve OpenSSL geliştirme başlıkları gerekir. Proje kökünden sabitlenmiş Rust araç zinciriyle derle ve geçici bir dizinde dene.

```sh
cargo build --locked
demo_dir=$(mktemp -d)
printf 'Merhaba\n' | target/debug/airdrop-workspace put "$demo_dir" not.txt
target/debug/airdrop-workspace get "$demo_dir" not.txt
cargo test --locked
```

Kütüphane mevcut paylaşım dizinindeki normal dosyaları okur. Dosya adlarını UTF-8 olarak alır ve mevcut `ad (1).uzantı` davranışını kullanır. Yükleme tamamlanınca dosyayı aynı dosya sistemi üzerinde tek bir bağlantı işlemiyle yayımlar. Dizin tanıtıcısını açık tutar, dosya okurken sembolik bağlantıları izlemez ve eşzamanlı yayınlarda mevcut dosyaların üzerine yazmaz. Geçici dosyalar için Linux'ta `/proc/self/fd` ve çıktı dosya sisteminde sabit bağlantı desteği gerekir. Bu çalışma alanı mevcut uygulama paketlerine henüz bağlanmadı.

## Komut satırından dosya gönderme

Depo kökündeki `airdrop` komutu Rust ile dosya gönderir ve HTTP sunucusuyla aynı `server.env` yapılandırmasını okur. `WATCH_DIR` ile hedef klasörü geçici olarak değiştirebilirsin.

```sh
./airdrop bir.pdf iki.jpg
./airdrop --zip bir.pdf iki.jpg
```

Her dosya için `Shared: dosya-adı` yazılır. Aynı ada sahip dosyalar numaralanır ve zaten paylaşım klasöründe bulunan bir dosya yeniden kopyalanmaz. `--zip` kaynak dosyaların toplamı 100 MiB’a kadar tek bir arşiv oluşturur. `setup` ve `uninstall` işlemlerini mevcut kurulum aracı yürütür.

Grafik oturumunda yerel ve ortak pano arasında metin aktarmak için aynı komutu kullanabilirsin.

```sh
./airdrop paste-clipboard
./airdrop copy-clipboard
```

`paste-clipboard` yerel panoyu ortak panoya, `copy-clipboard` ortak panoyu yerel panoya aktarır. Komutlar Wayland’da `wl-paste` ve `wl-copy`, X11’de `xclip` veya `xsel` kullanır. Ortak pano, UTF-8 metin ve 1 MiB sınırını HTTP sunucusuyla paylaşır.

Rust ile hazırlanan Debian paketinde kurulu `airdrop` komutu dosya, ZIP ve pano işlemlerini paketin içindeki Rust ikilisiyle yürütür. Kurulu ortak klasörü ve varsa `server.env` içindeki `WATCH_DIR` değerini kullanır. `airdrop setup` ve `airdrop uninstall` mevcut kurulum aracına gider.

## HTTP yüklemesini deneme

`airdrop-http`, Rust dosya çekirdeğini mevcut `PUT /files/{name}` sözleşmesine bağlayan yerel servistir. Geçici bir dizinle başlat.

```sh
cargo build --locked
target/debug/airdrop-http "$(mktemp -d)"
```

İkinci terminalden gönder.

```sh
printf 'Merhaba\n' | curl --fail-with-body -X PUT --data-binary @- http://127.0.0.1:6002/files/not.txt
```

Başarılı yükleme HTTP 201 ve `{"name":"not.txt","size":8}` döndürür. Servis yalnızca `127.0.0.1` üzerinde dinler ve doğrudan bu adresi kullanmanı bekler. Kaynak koddan çalıştırılan mevcut HTTP geçidinde bu servisi denemek için Rust servisini geçidin kullandığı aynı paylaşım diziniyle başlat. Ardından mevcut Node servisini normal yapılandırmasıyla ve `AIRDROP_RUST_UPLOAD_PORT=6002` ortam değişkeniyle çalıştır. Geçidin `PUT /push/files/{name}` ve dosya gezgininin `PUT /push/explorer/file` istekleri Rust'a gider. Rust, geçidin gönderdiği dizin kimliği kendi açık diziniyle eşleşmezse yüklemeyi 503 ile reddeder. Aynı ayar, dosya gezgininin listeleme, klasör oluşturma, indirme, kopyalama, dosya taşıma ve çöp kutusu işlemlerini de Rust servisine bağlar. Klasör ve çoklu seçim indirmeleri ile eski arşiv ucu Rust servisi tarafından ZIP olarak akışa verilir. Rust, dosya seçimini indirme öncesinde doğrular ve tarayıcıya iki dakika geçerli, tek kullanımlık bir indirme bileti verir. Bilet kullanıldığında dosya seçimi yeniden doğrulanır. Çöp kutusu, mevcut kayıt biçimini kullanır. Tarayıcının ortak pano HTTP ucu da bu ayarla Rust'a gider ve masaüstünün kullandığı aynı gizli dosyada 1 MiB'a kadar metin saklar. Geçit, dosya adlarının mevcut yerel sıralamasını korur. Bu geçiş kaynak koddan çalıştırılırken etkinleştirilen bir seçenektir.

## Tek komutla kaynak sunucusunu çalıştırma

Normal sunucu yapılandırmasıyla proje kökünde `bash scripts/start-rust-server.sh` çalıştır. Bu komut Rust ikilisini derler ve Node.js çalıştırmadan HTTP sunucusunu başlatır. Rust; sürüm, sağlık, VAPID açık anahtarı, bildirim aboneliği, doğrudan dosya yükleme ve eski ZIP arşivi uçlarını sunar. Dosya gezgininin listeleme, yükleme, indirme, kopyalama, taşıma ve çöp kutusu uçlarını da Rust sunar. Eski dosya adreslerini akış halinde dufs’a iletir ve ortak panoyu doğrudan Rust üzerinden sunar. İstemciler için varsayılan yerel port 6001, dufs için 5000’dir. Kaynak testlerinde bunlar `PORT` ve `AIRDROP_FILE_PORT` ile değiştirilebilir. Sunucunun VAPID yapılandırması mevcut kaynak başlatıcısındaki gibi gereklidir. Sunucuyu durdurunca Rust servisi de kapanır. Yönetilen modda `/ui/` içeriğini Rust sunar. Kurulu arayüz yerine depodaki arayüzü denemek için `AIRDROP_UI_DIR="$PWD/ui" bash scripts/start-rust-server.sh` çalıştır. Rust, HTTP üzerinden gelen dosya, pano ve abonelik değişiklikleri için mevcut güncelleme kilidini denetler. Bir işlem başlamışsa istemci bağlantısı kesilse bile Rust, disk yazımı veya temizlik bitene kadar güncellemenin beklemesini sağlar. Bu başlatmada Rust servisi paylaşım klasörünü tarar ve değişimi en az 1,6 saniye durduktan sonra yeni veya güncellenen dosyalar için bildirim gönderir. Mevcut dosyalar ilk taramada bildirim oluşturmaz. Web Push abonelikleri mevcut JSON biçiminde saklanır. Bildirimler mevcut VAPID anahtarlarıyla imzalanır, şifrelenir ve HTTPS üzerinden gönderilir. Bildirim hizmetinden 404 veya 410 alındığında Rust servisi, gönderim sırasında yenilenmemiş abonelikleri siler. Sağlık kontrolü ve tarayıcıya verilen VAPID açık anahtarı da Rust servisinden gelir. Açılışta bağlanılan paylaşım dizini taşınırsa veya aynı konuma yeni bir dizin konursa sağlık kontrolü 503 döndürür.

dufs’u aynı komutla başlatmak için `bash scripts/start-rust-server.sh --with-dufs` kullan. Rust, dufs hazır olana kadar sunucuyu hazır olarak bildirmez. dufs beklenmedik şekilde durursa HTTP sunucusu hata koduyla kapanır. Normal durdurmada Rust önce sürmekte olan HTTP isteklerinin bitmesini bekler ve sonra başlattığı dufs sürecini kapatır. dufs `PATH` üzerinden bulunur; özel ikili yolunu `AIRDROP_DUFS_BIN` ile verebilirsin.

Önceden derlenmiş bir ikiliyi `airdrop-http --server` ile doğrudan çalıştırabilirsin. Bu kip ortam değişkenlerini ve `AIRDROP_ENV_FILE` veya varsayılan `config/server.env` dosyasını okur. `AIRDROP_RUST_HTTP_BIN` ile `npm start` da bu ikiliyi başlatabilir. Ayrı başlatılan bir Rust servisine bağlanmak için `AIRDROP_RUST_UPLOAD_PORT` mevcut seçenektir. Bu durumda Rust sürecine `AIRDROP_MAINTENANCE_ROOT` olarak geçidin kullandığı uygulama kökünü verirsen aynı güncelleme kilidini ve işlem kayıtlarını kullanır.

Rust ile hazırlanan yönetilen paketin ilk çalıştırmasında Rust, ortak dosya ve ayar dizinlerini oluşturur. İlk VAPID anahtar çifti aynı `config/server.env` biçiminde kaydedilir. Var olan kimlik dosyası ve içindeki ayarlar sonraki başlangıçlarda korunur. Rust, `state/installation.json` sahiplik kaydını ve yerel dağıtımlarda kullanılan `runtime.json` ayarını mevcut biçimlerinde yazar. Kayıt başka bir veri dizinini veya dağıtım kaynağını gösteriyorsa hazırlık durur.

## HTTPS rölesi

`cargo build --release --locked --bin airdrop-relay` ile röle sunucusunu derle.
`target/release/airdrop-relay` mevcut röle ortam değişkenlerini, TLS sertifikasını ve özel anahtarı kullanır. Mevcut masaüstü istemcisiyle cihaz kaydı, HTTP tünelleri ve akış halinde dosya aktarımı doğrulandı. [Röle yapılandırması](device-sharing.md)

`cargo build --release --locked --bin airdrop-relay-client` ile istemciyi derleyebilirsin. Masaüstünü başlatmadan önce `AIRDROP_RUST_RELAY_CLIENT_BIN` değerini ikilinin mutlak yoluna ayarlarsan yönetilen röle seçeneği cihaz kaydını ve tünel bağlantısını Rust üzerinden yürütür. İstemci iki röle uygulamasıyla da TLS, eşleştirme, akış halinde aktarım ve yeniden bağlanma testlerinden geçti.

## Uygulama içi güncelleme

Rust ikilileriyle hazırlanan betik kurulumunda masaüstü süreci güncelleme paketinin HTTPS bağlantısını açar. Rust gelen baytları akış halinde yazar ve indirmenin boyutu ile SHA-256 değeri sürüm bildirimindekilerle eşleştiğinde arşivi açar. Yalnızca `app/` altındaki normal dosya ve dizinler açılır. Toplam açılan veri 2 GiB ile sınırlıdır. Gerekli uygulama dosyaları ve sürüm doğrulandıktan sonra hazırlanan dizin kurulum aşamasına verilir. Paket yöneticisinin denetimindeki kurulumlar kendi güncelleme kaynaklarını kullanır.

Rust, kurulum sırasında güncelleme kilidini ve işlem günlüğünü yazar, çalışan uygulama dizinini yedekler ve hazırlanan dizini yerine alır. Kurtarma ikilisi uygulama dizininin dışında kalır ve kesinti sonrasında aynı günlükten yedeği geri yükleyebilir. Servis yetkilendirmesini ve yeniden başlatmayı mevcut başlatıcı yürütür.

## Linux cihazlar arası aktarım

Rust, mevcut `_airdrop-linux._tcp.local.` DNS-SD hizmetini duyurur ve sorgular. Duyurulan ve önceki eşleştirmeden saklanan adresleri etkin yerel ağ arayüzleriyle karşılaştırır. Aynı ağda bulunmayan adresleri eler ve IPv6 link-local adreslerine ilgili arayüzü ekler. Ağ arayüzü değiştiğinde keşif yenilenir ve HTTPS dinleyicisi açık kalır.

Rust ikilileriyle hazırlanan masaüstünün giden HTTPS istekleri Rust üzerinden çalışır. İstemci kendi sertifikasını sunar ve HTTP isteğini göndermeden önce karşı cihazın sertifika parmak izini doğrular. Mevcut Nearby alıcılarıyla aynı HTTP protokolü kullanılır.

Gelen HTTPS bağlantılarını Rust kabul eder ve istemcinin sertifikaya ait özel anahtarı kullandığını TLS üzerinden doğrular. Rust, sertifikanın parmak izini masaüstünün eşleştirme ve aktarım akışına özel bir Unix soketi üzerinden iletir.

Rust, cihaz tanıtımı ve aktarım durumu sorgularını doğrudan yanıtlar. Durum sorgusu sırasında eşleştirme kaydı ve aktarımın hangi cihaza ait olduğu denetlenir. Bir cihaz unutulduğunda sonraki durum sorguları reddedilir.

Rust, iki cihazın sertifika parmak izinden eşleştirme kodunu üretir. Masaüstünde onay verildikten sonra güven kaydı Rust tarafından mevcut `trusted.json` dosyasına yazılır. Yeni eşleştirilen cihaz için otomatik kabul kapalı başlar.

Rust, yeni bir aktarım için geçici parçaları tutan dosya sistemi ile alım klasörünün boş alanını kontrol eder. İkisi aynı dosya sistemindeyse, parçalar ve tamamlanan dosya bir süre birlikte diskte kaldığı için iki kopyaya yetecek alan gerekir.

Rust, kullanıcı onayından sonra alıcının ilk aktarım kaydını mevcut günlük biçiminde oluşturur. Yeniden denemede cihazı ve dosya listesini kayıtla karşılaştırır ve doğrulanmış parçaları bildirir. Rust, alıcıdaki aktarım geçmişini mevcut günlüklerden okur. İptal edilen aktarımın geçmiş kaydını korur ve alım klasörüne henüz yerleştirilmemiş parçalarını temizler.

Rust ikilileriyle hazırlanan masaüstünde alıcı, gelen parçanın boyutunu ve SHA-256 değerini Rust ile doğrular. Parçayı diske yazıp aktarım günlüğünü kaydettikten sonra gönderene onay verir. Kesilmiş aktarımın diskteki parçalarını Rust ile yeniden doğrular. Son dosya yazılırken her parçanın boyutu ve SHA-256 değeri kontrol edilir. Rust aynı akışta dosyanın tamamının SHA-256 değerini hesaplar. Doğrulanan dosyayı mevcut dosyalara dokunmadan alım klasörüne yerleştirir ve aktarım günlüğünü günceller. İşlem dosya yerleştikten sonra kesilirse sonraki deneme, günlüğe kaydedilen dosya kimliği ve SHA-256 değeriyle aynı dosyayı tanır.

Gönderen, dosya listesini, boyutları ve SHA-256 değerlerini Rust’ta hazırlar. Rust, her dosyanın istenen parçalarını aynı açık dosyadan okur ve her parçanın SHA-256 değerini hesaplar. Okumanın iki yanında ve alıcıya son doğrulama isteğini göndermeden önce dosya kimliği kontrol edilir. Dosya değişirse aktarım durur. Önceki aktarımı sürdürmek için dosya listesi ile içerik özetleri aktarım günlüğündekilerle eşleşmelidir.

Rust, gönderenin geçmişini aynı `outgoing.json` biçiminde okur ve kaydeder. Bu geçmiş dosyası 31 MiB ile sınırlıdır. Uygulama yeniden başladığında hazırlık, bekleme veya gönderim aşamasında kalan kayıtlar kesildi olarak görünür. Aynı aktarımı yeniden denemek için dosya yolları ve dosya listesi korunur.

Rust, cihazın TLS kimliğini `identity.json` dosyasından yükler veya ilk çalıştırmada oluşturur. Güvenilen cihaz ve eşleşme ayarlarını mevcut `trusted.json` biçiminde saklar. Mevcut sertifika ve özel anahtar kullanıldığı için cihaz parmak izi korunur.

## Geçiş sırası

Masaüstünün QR eşleştirmesini, çalışma alanı HTTP geçidini ve misafir paylaşımını Rust üzerinden denemek için `cargo build --release --locked --bin airdrop-share-gateway` çalıştır. Masaüstünü kaynak koddan başlatırken `AIRDROP_RUST_SHARE_GATEWAY_BIN` değerini derlenen ikilinin mutlak yoluna ayarla. Bu seçim yerel ağ ve HTTPS rölesi üzerinden kurulan oturumlarda geçerlidir. Misafir oturumu ve dosya akışları Rust sürecinde çalışır. Rust, misafirlerden gelen yüklemeleri her davet için oluşturulan ayrı klasöre kaydeder. Masaüstü arayüzü seçilen dosyaları Rust’a iletir ve dönen davetle QR kodunu oluşturur.

Yerel bir Debian paketiyle Rust servislerini denemek için sırasıyla `npm run prepare-desktop -- --with-rust`, `npm run package --prefix desktop` ve `npm run package:deb` çalıştır. İlk komut sabitlenmiş Cargo bağımlılıklarıyla Rust ikililerini derleyip masaüstü paketinin `core/bin` dizinine hazırlar. Masaüstü paylaşım geçidini ve yönetilen HTTPS röle istemcisini otomatik kullanır. Paketin arka uç başlatıcısı yerel HTTP API’sini Rust ile çalıştırır. Rust, paketle gelen dufs sürecini de başlatıp kapatır. Masaüstünden ortak klasöre dosya gönderme, ZIP ve panodan dosya yapıştırma işlemleri Rust dosya çekirdeğini kullanır. Ortak pano metni, klasör listeleme ve oluşturma, dosya taşıma ve kopyalama ile çöp kutusu işlemleri de Rust üzerinden çalışır ve mevcut kayıtları kullanır. Dosya gezgininden indirmede Rust, seçilen dosyaları veya klasör arşivini akış halinde aktarır. Kayıt konumunu masaüstünün sistem penceresi belirler. Standart `npm run prepare-desktop` bir sonraki derlemeyi mevcut paket düzenine hazırlar.

| Bileşen | Rust'ta teslimat ve doğrulama |
| --- | --- |
| Yerel depolama ve servis | Yükleme ucu bağımsız Rust servisinde ve mevcut HTTP geçidinin isteğe bağlı yönlendirmesinde çalışıyor. Dosya gezgini uçlarını taşırken API yanıtlarını ve disk yerleşimini karşılaştır. Ardından clipboard, arşiv, misafir paylaşımı, bildirim ve bağlantı yönetimini taşı. |
| Cihazlar arası aktarım | Eşleştirme, açık kullanıcı onayı, şifreleme, iptal, aktarım geçmişi ve kesintiden sonra devam etme davranışını koru. Paketlenmiş uygulamada Linux cihazlar arası aktarımı iki yönde doğrula. |
| Masaüstü ve web | Masaüstünde Rust uygulaması, tarayıcıda Rust/Wasm istemcisi oluştur. Dosya seçimi, yerel paylaşım, clipboard, bağlantı ve güncelleme akışlarını mevcut giriş noktalarıyla karşılaştır. Tarayıcıya özgü bağlantı kodu derleme sırasında üretilebilir. |
| Röle ve dağıtım | Röle protokolünü, kurulum ve paketleme araçlarını taşı. İmzalı paket yükseltmesinde önceki uygulama verilerini, alım dizinini ve güncelleme kayıtlarını doğrula. |

Mevcut sürüm, davranış karşılaştırması ve eski kurulumlardan yükseltme testleri için referans. Önce Rust bileşenleri kendi giriş noktalarında çalıştırılacak. Paketlerin varsayılan uygulaması, ilgili özellikler ve yükseltme sınandıktan sonra değiştirilecek.
