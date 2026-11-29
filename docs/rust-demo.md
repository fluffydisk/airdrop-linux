# Airdrop Linux Rust demosu

Demo, dosya yükleme, listeleme, indirme ve ortak pano için tek bir Rust ikilisi çalıştırır. Arayüzü sunucu oluşturur. Tarayıcıda JavaScript kapalıyken de kullanılabilir.

Linux'ta derleme için sabitlenmiş Rust araç zinciri, bir C derleyicisi, `pkg-config` ve OpenSSL geliştirme başlıkları gerekir. Depo kökünde çalıştır.

```sh
cargo run --locked --bin airdrop-demo -- ./demo-files
```

Terminalde yazan bağlantıyı tarayıcıda aç. `demo-files` dizini gerekirse oluşturulur. Bir dosya en fazla 100 MiB olabilir. Aynı adlı bir dosya yüklenirse gelen dosyaya numara eklenir. Pano 1 MiB'a kadar UTF-8 metin saklar. Uygulama yeniden başlatıldığında dosyalar ve pano dizinde kalır, erişim bağlantısı yenilenir.

Telefondan denemek için bilgisayarın aynı Wi-Fi ağındaki IP adresini kullan. Aşağıdaki örnekteki adresi kendi bilgisayarının adresiyle değiştir.

```sh
cargo run --locked --bin airdrop-demo -- ./demo-files 192.168.1.20:6010
```

Terminalde çıkan bağlantıyı telefonda aç. Bağlantı, dosyaları ve panoyu okuma ve yazma yetkisi verir. Yerel ağ erişimi HTTP kullandığı için bu seçeneği güvendiğin bir ağda ve demo için ayırdığın bir klasörle kullan.
