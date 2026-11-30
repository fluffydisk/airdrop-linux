# Airdrop Android önizlemesi

Android 8 ve üzeri ARM64 ve x86_64 cihazlarda çalışır. Android uygulaması, Airdrop’a özel bir Tailscale düğümünü açılışta başlatır. Bir tarayıcıda Tailscale oturumunu açtıktan sonra Airdrop’a dön ve Android ile Linux’un aynı tailnet’te bulunduğundan emin ol.

## Linux ile dosya paylaş

1. Linux’ta Airdrop v2’yi aç, Tailscale’e bağlan ve **Copy workspace link** seçeneğini kullan.
2. Android’de **Transfer** ekranına bağlantıyı yapıştır. **Load files** ile listeyi getir.
3. **Choose file to send** ile Linux’a dosya gönder. Listedeki **Receive** düğmesi Linux’taki dosyayı telefona indirir.
4. **Files → Save copy** ile telefona gelen dosyanın bir kopyasını Android dosya seçicisinden istediğin konuma kaydet.

**Files → Open phone workspace** telefonda dosya alabilen bir bağlantı açar. Tailnet’e bağlı bir tarayıcıdan bu bağlantıyı açıp dosya gönderebilir ve paylaşılan dosyaları indirebilirsin. Bağlantıyı bilen ve tailnet kurallarının izin verdiği cihazlar çalışma alanına erişebilir. İşin bittiğinde **Close phone workspace** seçeneğini kullan.

Bir aktarımda tek dosya gönderilir. Yükleme sınırı 100 MiB, Android’e indirme sınırı 1 GiB. Tailscale kimliği sonraki açılışlar için uygulamanın özel alanında saklanır. Android uygulama sürecini durdurduğunda bağlantı ve açık telefon çalışma alanı kapanır.

## Paket üret

Java 21 JDK, Go 1.27.3, Android SDK Platform 35, Build Tools 35.0.0, NDK r28c ve `zip` ile Linux x86_64 üzerinde derle.

```sh
bash android/build.sh
```

Arşiv varsayılan olarak `release/android/airdrop-android-0.1.0.apk` yoluna yazılır. Yerel derlemelerde önizleme imzası için çalışma alanında özel bir anahtar oluşturulur. Dağıtım için mevcut bir imza kullanmak üzere `AIRDROP_ANDROID_KEYSTORE`, `AIRDROP_ANDROID_KEYSTORE_PASSWORD` ve `AIRDROP_ANDROID_KEY_ALIAS` değerlerini derleme ortamında tanımla.

iOS ve iPadOS desteği [ürün yol haritasında](../PRODUCT.md) yer alıyor.
