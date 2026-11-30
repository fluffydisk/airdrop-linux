# Airdrop Linux Rust masaüstü

Linux masaüstü uygulaması ortak dosya klasörünü ve panoyu yönetir. Uzaktaki cihazlar, aynı tailnet’e bağlıyken çalışma alanını tarayıcıdan kullanır.

Paket, önceki masaüstü görünümünü orijinal stil dosyası ve ikonlarla açar. Arayüz, paketteki Chromium penceresinde görüntülenir. Dosya, pano ve Tailscale işlemlerini Rust uygulaması yürütür.

## Paketi çalıştır

Arşivi çıkardıktan sonra içindeki `bin/airdrop-desktop` dosyasını bir grafik oturumunda aç.

```sh
tar -xzf airdrop-linux-rust-x86_64.tar.gz
./airdrop-linux-rust/bin/airdrop-desktop
```

Paket, userspace Tailscale bileşeni olan `airdrop-tsnet` ikilisini beraberinde getirir. Airdrop kendi Tailscale oturumunu açar. İlk kullanımda **Connect Tailscale** seçeneğine bas, ardından **Open Tailscale sign-in** ile gelen bağlantıyı tarayıcıda aç ve hesabında cihazı onayla. Tailnet cihaz onayı istiyorsa yönetici yeni cihazı onaylamalıdır. MagicDNS ve HTTPS sertifikaları açıksa çalışma alanı HTTPS adresini kullanır. Bu ayarlar kapalıysa tarayıcı, şifreli Tailscale tüneli üzerinden doğrudan cihazın Tailscale IP adresine bağlanır.

Üst çubukta **Connected** göründüğünde **Settings** üzerinden **Copy workspace link** ile adresi kopyala. Telefonda `.ts.net` adresi açılmıyorsa **Copy direct IP link** ile alternatif adresi dene. Yalnızca IP bağlantısı hazırsa **Copy workspace link** zaten o adresi kopyalar. Kenar çubuğundaki **Open web app** bu bilgisayarda tarayıcıyı yerel adrese açar.

Alıcı cihazın aynı tailnet’te olduğundan ve ağ kurallarının Airdrop cihazına erişime izin verdiğinden emin ol. Kurallar HTTPS için 443, doğrudan IP için 80 numaralı TCP portuna izin vermelidir. Uygulama bağlantıyı yerel olarak kontrol eder. Bu kontrol alıcı cihazın izinlerini ölçemez. Sistem Tailscale’i de etkinse arayüz olası çakışmayı gösterir.

Bağlantıyı bilen ve tailnet kuralları tarafından izin verilen cihazlar dosya ve panoyu okuyup yazabilir. Uygulama kapanınca paylaşım durur. Sonraki açılışta Tailscale kimliği korunur ve çalışma alanı bağlantısı yenilenir.

**Use local workspace** ile bağlantıyı daha sonra kurabilirsin. Dosyaları pencereye bırakabilir veya **Transfer** altında **Choose files** ile seçebilirsin. Aynı adlı dosyaya numara eklenir. **Shared folder** dosya yöneticisini açar. **Files** altında **Save a copy** ile dosyayı başka bir klasöre kaydedebilirsin. **Clipboard** altında **Share text** metni çalışma alanına kaydeder. **Copy to computer** metni sistem panosuna alır. Tarayıcıdan en fazla 100 MiB boyutunda tek dosya yüklenebilir.

Veriler varsayılan olarak `${XDG_DATA_HOME:-$HOME/.local/share}/airdrop-linux-rust` altında saklanır. Ayrı bir deneme için `--data-dir DIRECTORY` kullanabilirsin. Linux’ta pencere için OpenGL, bağlantıları açmak için `xdg-open`, yerel dosya seçim penceresi için masaüstünün XDG portalı gerekir.

## Paketi derle

Depo kökünde sabitlenmiş Rust araç zinciri, C derleyicisi, `pkg-config`, OpenSSL geliştirme başlıkları, Node.js ve npm, `curl`, `unzip` ve `tar` ile aşağıdaki komutu çalıştır. Derleme betiği sabitlenmiş Go araç zincirini ve Tailscale kaynak bağımlılıklarını doğrular.

```sh
bash scripts/package-rust-desktop.sh
```

Arşiv `release/rust-desktop/` altında oluşturulur. Betik, üzerinde çalıştığı Linux mimarisi için paket üretir.
