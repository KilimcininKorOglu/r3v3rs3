+++
title = "Yapılandırma ve veri depolama"
description = "r3v3rs3'ün durumunu, yedeklerini ve felaket kurtarmayı nerede tuttuğu"
weight = 1
+++

r3v3rs3; sunucu yapılandırmasını, ters proxy kurallarını, portları, erişim listelerini, ACME ayarlarını, kullanıcı hesaplarını ve deployment platformu verilerini [yapılandırma dizininde](#yapilandirma-dosyalari) yer alan birleşik bir SQLite veritabanında (`r3v3rs3.db`) saklar.

- **Birleşik SQLite Veritabanı (`r3v3rs3.db`)**: Atomik transaction'lar ve WAL modu sayesinde yüksek eşzamanlılık, kesintisiz veri bütünlüğü ve restart sonrasında sıfır kayıp güvencesi sunar. Portlar, ters proxyler ve erişim listelerindeki yapılandırma değişiklikleri parçalı upsert ve hedefli silme işlemleriyle yürütülür; tüm tabloyu silip yeniden oluşturma yükünü önler ve değişmeyen kayıtların güncellenme zaman damgalarını korur.
- **Ana Şifreleme Anahtarı (`r3v3rs3.key`)**: Hassas kimlik bilgileri (DNS API anahtarları, ACME hesap anahtarları, Git token'ları, ortam değişkeni gizli değerleri), `0600` dosya izinlerine sahip `r3v3rs3.key` anahtarı ile AES-256-GCM kullanılarak mühürlenir. Sunucu ayarlarındaki gizli değerler (bildirim webhook'unun token'ı, MaxMind lisans anahtarı ve etcd parolası) da diğer ayarlardan ayrı olarak aynı yolla mühürlenir. Bu yüzden `r3v3rs3.db` dosyasının tek başına bir kopyası bu değerleri içermez. 3.10.2'den sonraki bir sürüm ilk açılışında, eski sürümün düz metin olarak sakladığı değerleri mühürler. Bu değerleri açan anahtar yoksa sunucu diğer ayarları yine yükler ve mühürlü değerler veritabanında kalır. Proxy'lerin, erişim listelerinin ve uygulama proxy ayarlarının OIDC client secret'ları da kendi satırlarının içinde aynı yolla mühürlenir. Bir client secret'ı açan anahtar yoksa proxy yine yüklenir, sağlayıcı girişi reddeder ve mühürlü değer veritabanında kalır. 3.10.2 ve önceki sürümler mühürlü client secret'ı secret'ın kendisi olarak okur. Bu yüzden eski bir sürüme döndükten sonra client secret'ı yeniden girin veya yükseltmeden önceki bir yedeği geri yükleyin.
- **Diskte Saklanan Dosyalar**: TLS PEM sertifika ve private key dosyaları `certs/<tür>/<id>/*.pem` altında diskte dosya olarak tutulur (göreli yolları `r3v3rs3.db` içinde saklanır). Harici JSON veri setleri (`cdn-ranges.json`, `app-store.json`, `engines.json`) katalog senkronizasyonu için diskte dosya olarak kalır.
- **Log Ayrıştırma (`log.db`)**: Yüksek frekanslı tracing ve istek kayıtları, `r3v3rs3.db` üzerinde kilitlenmeyi ve şişmeyi önlemek için ayrı bir `log.db` veritabanında tutulur.
- **Otomatik Legacy Migrasyon**: Yapılandırma dizininde eski düz dosyalar (`config.toml`, `ports.toml`, `proxies.toml`, `access_lists.toml`, `acme.toml`, `dns-credentials.toml`, `accounts.toml`, `notifications.json` veya `platform.db` / `platform.key`) tespit edildiğinde r3v3rs3 açılışta bu verileri otomatik olarak `r3v3rs3.db` veritabanına aktarır ve orijinal dosyaları güvenle `*.migrated` olarak yeniden adlandırır; böylece hiçbir veri kaybı yaşanmaz. İstisna `acme.toml` dosyasıdır: Dosya secret'ları düz metin olarak içerir. Bu yüzden r3v3rs3, kayıtlar veritabanında şifrelendikten sonra bu dosyayı ve önceki sürümden kalan `acme.toml.migrated` dosyasını siler. Diğer `*.migrated` dosyaları yapılandırma dizininde kalır ve r3v3rs3 onları bir daha okumaz. `config.toml.migrated` ve `accounts.toml.migrated` dosyaları düz metin secret'lar içerebilir (örneğin token'lar, parola özetleri ve TOTP seed'leri). Ayarların ve hesapların panelde eksiksiz olduğunu doğruladıktan sonra `*.migrated` dosyalarını elle silin. r3v3rs3'ün ayrıştıramadığı bir dosya yerinde kalır. Bu dosya `config.toml`, `ports.toml` veya `proxies.toml` ise siz dosyayı düzeltene kadar sunucu başlamaz. Diğer dosyalarda sunucu, dosyanın içeriği olmadan başlar. Dosyanın adını ve hatanın satır numarasını sunucu log'una yazar.

Panelin ayarlar sayfası sunucu çalışırken bütün ayarları yönetir ve değişiklikler restart gerekmeden derhal uygulanır. İstisna `worker_mode`'dur: process mimarisini değiştirir; ayarlardan veya CLI'dan tanımlanabilir ve restart ile geçerlilik kazanır.

## Yapılandırma Yedeği ve Geri Yükleme

r3v3rs3 tüm yapılandırmasını (ayarlar, portlar, proxy'ler, erişim listeleri, ACME yapılandırmaları ve depolama dosyaları) tek bir JSON yedek dosyasına aktarabilir ve başka bir sunucuya geri yükleyebilir:

- **Gizli anahtarlar maskeli**: Webhook belirteçleri, proxy ve erişim listesi parola özetleri ve ACME sağlayıcı API anahtarları gibi hassas bilgiler yedek dosyasında maskelenir; böylece yedekler güvenle saklanabilir ve taşınabilir. Yedeği geri yüklediğinizde sunucu kendi secret'larını korur. Yedekteki bir Forward Auth URL'inde veya sunucu URL'inde `[REDACTED]` varsa ve bu URL sunucuda kayıtlı değilse sunucu yedeği reddeder ve hiçbir şeyi değiştirmez. Bu durumda önce secret'ları yedek dosyasına yazın.
- **Hesaplar hariç**: Kullanıcı hesapları yapılandırma yedekleme ve geri yükleme işlemlerine kesinlikle dahil edilmez. Bir sunucuya yedek geri yüklendiğinde mevcut yönetici hesapları ve parolaları değişmeden korunur.
- **Platform uygulamaları hariç**: Dosya, deployment platformunun uygulamalarını ve [uygulamanın proxy ayarlarını](@/reference/platform.tr.md#uygulamanin-proxy-ayarlari) içermez. İkisi de [felaket kurtarma yedeğinde](#felaket-kurtarma-sifreli-platform-yedekleri-s3) bulunur.

### WebUI

**Yedekler** sayfasını (`/backups`) açın ve **Yapılandırma Yedeği** sekmesine gidin:
- `r3v3rs3-config-backup-<zaman_damgası>.json` dosyasını indirmek için **Yedeği İndir** düğmesine tıklayın.
- **Yedeği Geri Yükle** seçeneğine tıklayarak geçerli bir JSON yedek dosyası seçin. Yapılandırma uygulanmadan önce bir onay iletişim kutusu gösterilir.

### CLI

`r3` CLI yedekleme ve geri yükleme için komutlar sunar:

```bash
# Yapılandırma yedeğini bir dosyaya aktarma
$ r3 config backup -o r3v3rs3-backup.json

# Yedeği standart çıktıya verme (scriptler veya uzak yedekleme için)
$ r3 config backup

# Yapılandırmayı bir dosyadan geri yükleme
$ r3 config restore -f r3v3rs3-backup.json

# Yapılandırmayı standart girdiden geri yükleme
$ cat r3v3rs3-backup.json | r3 config restore -f -

# Ayarları gösterme, ardından düzenlenmiş kopyayı kaydetme (JSON veya YAML dosyası, standart girdi için '-')
$ r3 config get > settings.json
$ r3 config update settings.json
```

### MCP

`backup_config` ve `restore_config` araçları aynı işi yapar. `backup_config` aracının yanıtını `restore_config` aracına `backup` argümanı olarak verin. `test_notification` aracı ve `r3 config test-notification` komutu, kayıtlı bildirim webhook'una bir test mesajı gönderir.

### REST API

- `GET /api/config/backup`: Tam `ConfigBackup` nesnesini döner. `admin` yetkisi gerektirir.
- `POST /api/config/restore`: `ConfigBackup` JSON yükünden yapılandırmayı geri yükler. Bütün portları, proxy'leri, erişim listelerini ve ayarları kesinti olmadan anında yeniden yükler. `admin` yetkisi gerektirir ve denetim kaydına (`RestoreConfig`) işlenir.

## Felaket Kurtarma & Şifreli Platform Yedekleri (S3)

Standart JSON yapılandırma yedeklerinden farklı olarak, **Felaket Kurtarma Paketleri** (`.r3bundle`), r3v3rs3'ün ve Coolify benzeri uygulama dağıtım platformunun tüm çalışma durumunu AES-256-GCM ile şifrelenmiş tek bir arşivde saklar:

- **Tüm Durum Dahil**: `r3v3rs3.db` (tüm ayarları, portları, proxy'leri, erişim listelerini, ACME sertifikalarını, kullanıcı hesaplarını, uygulamaları, dağıtımları, veritabanlarını ve ortam değişkenlerini barındıran birleşik SQLite veritabanı), bu veritabanını açan şifreleme anahtarları (`r3v3rs3.key` ve varsa `r3v3rs3.key.old` ile `r3v3rs3.key.new`), kümeleme mühür anahtarları (`keys/`), TLS sertifikaları ve özel anahtarları (`certs/`) ve varsa eski yedek dosyaları eksiksiz olarak arşivlenir.
- **AES-256-GCM Şifreleme**: Paket, zorunlu bir parolayla AES-256-GCM standardında şifrelenir. Anahtarı Argon2id, rastgele bir tuzla bu paroladan türetir. Sunucu paketi küçük parçalar hâlinde okur, şifreler ve geri yükler, bu yüzden büyük bir paket daha fazla bellek kullanmaz. Bu sürümün oluşturduğu paketi yalnızca 3.10.3 ve sonraki sürümler açar. Eski sürümlerin oluşturduğu paketler de geri yüklenir. Ancak sunucu, eski bir paketi açarken tamamını bellekte tutar ve 512 MiB'tan büyük olanı reddeder. Parolasız bir yedekleme veya geri yükleme isteği `400 disaster_recovery_passphrase_required` ile reddedilir.
- **İzleme Ayarları Dahil**: Uyarı kuralları (`anomaly_rules.json`) ve Certificate Transparency izleyicisi (`ct_monitor.json`) her zaman pakete girer.
- **İsteğe Bağlı Yerel Yedekler**: Yerel veritabanı yedekleri, log arşivleri ve volume yedekleri (yapılandırma dizinindeki `backups/` dizini) varsayılan olarak pakete girmez. Sunucunun diski kaybolursa onlar da kaybolur. Yedek ayarlarında bir S3, SFTP veya rsync hedefi yapılandırın ya da bu yedekleri pakete ekleyin. Bunun için WebUI'da **Bu sunucudaki veritabanı ve volume yedeklerini de ekle** seçeneğini işaretleyin, CLI'da `--include-backups`, API'de ve MCP'de `include_backups` kullanın. Paket bu yedeklerin boyutu kadar büyür. Diskte 1 GiB'tan az boş alan kalacaksa yedekleme reddedilir. Geri yükleme, bu yedekleri sunucudaki mevcut yedeklere ekler. Bunun için `backups/` dizini, yapılandırma diziniyle aynı dosya sisteminde olmalıdır. Çalışan volume'lerin verisi hiçbir zaman pakete girmez.
- **Sunucu Durumu Yoksa Reddedilir**: Yapılandırma dizininde sunucu durumu yoksa (örneğin yanlış bir yol verildiyse) veya veritabanının anahtar dosyası eksikse yedekleme hata verir, çünkü böyle bir paketi hiçbir sunucu geri yükleyemez.
- **Uygulamadan Önce Denetim**: Geri yükleme, paketi önce yapılandırma dizininde yalnızca sunucu hesabının okuyabildiği bir dizine açar ve içindeki veritabanını denetler. Yanlış parola, bozuk paket veya sunucu durumunu içermeyen paket reddedilir ve sunucunun hiçbir dosyası değişmez. Yedeklemede de geri yüklemede de sabit bir boyut sınırı yoktur. Geri yükleme, paketin açık boyutu kadar boş disk alanı gerektirir. Paketi siz yüklüyorsanız paket dosyası kadar alan da gerekir. Diskte 64 MiB'tan az boş alan kalacaksa geri yükleme durur.
- **Kendini Yeniden Başlatma**: WebUI, `r3` CLI, API veya MCP üzerinden yapılan bir geri yüklemeden sonra sunucu isteği yanıtlar ve kendini yeniden başlatır. Önce süren istekleri bitirir ve bunun için en fazla `shutdown_graceful_timeout` kadar bekler. Ardından geri yüklenen durum, veritabanı açılmadan önce eskisinin yerine geçer. Portlar, geri yüklemenin bitmesinden sunucu yeniden açılana kadar kapalı kalır. Uygulamaların container'ları çalışmaya devam eder.
- **Otomatik S3 Senkronizasyonu**: Veritabanı yedekleme ayarlarında S3 uzak depolama yapılandırıldığında, oluşturulan felaket kurtarma yedekleri otomatik olarak uzak bucket içindeki `{prefix}/disaster-recovery/` altına yüklenir. Yükleme başarısız olursa istek sebebini yazan bir hata döner (`500 s3_operation_failed`), hata sunucu log'una ve denetim kaydına yazılır. Yerel yedek listede **Yalnızca Yerel** olarak kalır.
- **Tek Komutla Felaket Kurtarma**: Sıfırdan kurulan yeni bir sunucuya tek bir komutla tüm platformu ve verileri eksiksiz aktarabilme imkanı sunar.

### WebUI

**Yedekler** sayfasını (`/backups`) açın ve **Platform Felaket Kurtarma** sekmesine gidin:
- Şifreleme **Parolasını** girin ve **Uzak S3 depolamasına yükle** seçeneğini işaretleyin.
- **Şifreli Yedek Oluştur** düğmesine tıklayarak anlık bir `.r3bundle` paketi oluşturun.
- Tablo üzerinden standart eylem simgeleriyle mevcut yedekleri indirin, geri yükleyin veya silin.
- **.r3bundle Yükle ve Geri Yükle** seçeneğiyle harici bir yedek dosyasını yükleyip tüm platform durumunu onay iletişim kutusuyla geri yükleyin.
- **S3'teki Kopyalar** kartı, yedek ayarlarındaki S3 bucket'ında duran paketleri listeler. Bu sunucuda yerel kopyası olmayan paketler de listede görünür. Bir kopyayı buradan indirin, geri yükleyin veya silin. Kart, yedek ayarlarında bir S3 bucket'ı tanımlıysa görünür.

### Uzaktan Yönetim CLI Komutları

`r3` CLI istemcisi felaket kurtarma için tam uzaktan yönetim imkanı sunar:

```bash
# Tüm felaket kurtarma snapshot paketlerini listele
$ r3 dr list

# Şifreli snapshot paketi oluştur ve uzak S3 depolamasına eşitle
$ r3 dr create --passphrase "gizli-parolam"

# Yerel veritabanı ve volume yedeklerini de ekle
$ r3 dr create --passphrase "gizli-parolam" --include-backups

# Bir snapshot ID'sinden platform durumunu geri yükle
$ r3 dr restore <id> --passphrase "gizli-parolam"

# Snapshot paketini (.r3bundle) yerel diske indir
$ r3 dr download <id> -o backup.r3bundle

# Yerel bir paket dosyasından doğrudan geri yükle
$ r3 dr restore-upload -f backup.r3bundle --passphrase "gizli-parolam"

# S3 bucket'ındaki kopyaları listele
$ r3 dr list-s3

# S3 bucket'ındaki bir kopyayı indir, geri yükle veya sil
$ r3 dr download-s3 <id> -o backup.r3bundle
$ r3 dr restore-s3 <id> --passphrase "gizli-parolam"
$ r3 dr delete-s3 <id>
```

`r3 dr delete` yalnız sunucudaki paketi siler, S3 kopyası kalır. `r3 dr delete-s3` yalnız S3 kopyasını siler. Sunucu eski S3 kopyalarını kendiliğinden silmez.

### CLI (Yeni Sunucuda Tek Komutla Geri Yükleme)

Yeni bir sunucuda `r3v3rs3` kurulduktan sonra önce sunucuyu durdurun. Bir process veritabanını kullanırken komut geri yüklemeyi reddeder ve hiçbir dosyayı değiştirmez:

```bash
# Sunucuyu durdurma
$ sudo systemctl stop r3-server

# Şifreli yedek paketinden tüm platform durumunu geri yükleme
$ sudo r3-server disaster-recovery restore --config-dir /etc/r3v3rs3 --file backup.r3bundle --passphrase "gizli-parolam"

# Geri yüklenen dosyaları servisin hesabına verme
$ sudo chown -R r3v3rs3:r3v3rs3 /etc/r3v3rs3

# Sunucuyu tüm uygulamalar, sertifikalar ve hesaplarla başlatma
$ sudo systemctl start r3-server
```

Elinizde paket dosyası yoksa S3 bucket'ından geri yükleyin: yeni sunucuyu başlatın, deploy platformunu açın ve yedek ayarlarına aynı S3 bucket'ını ve önekini kaydedin. Ardından kopyayı **S3'teki Kopyalar** kartından veya `r3 dr restore-s3` ile geri yükleyin. Paketin parolası gerekir. Sunucu, indirme ve geri yükleme isteklerine ancak kopyanın tamamını S3'ten aldıktan sonra yanıt verir. Paneli bir proxy üzerinden açıyorsanız proxy'nin **İstek Timeout'u (Saniye)** değerini bu süreden uzun tutun veya panelin kendi adresini kullanın. Varsayılan değer 60 saniyedir.

CLI üzerinden anlık felaket kurtarma yedeği alma:

```bash
# Parola ile felaket kurtarma yedeği oluşturma
$ sudo r3-server disaster-recovery backup --config-dir /etc/r3v3rs3 --output /var/backups/r3v3rs3.r3bundle --passphrase "gizli-parolam"
```

Sunucu bu sırada çalışmaya devam edebilir. `--output` verilmezse paket yapılandırma dizinindeki `disaster-recovery` dizinine yazılır; panel, API, MCP ve `r3 dr list` onu sunucunun aldığı bir yedek gibi gösterir. Bu durumda komutu servisin hesabıyla çalıştırın (`sudo -u r3v3rs3`); böylece sunucu dosyaları okuyabilir ve silebilir. `--output` ile verilen yoldaki paket bu listede yer almaz. Paketi yedek ayarlarındaki S3 bucket'ına, `{prefix}/disaster-recovery/` altına da kopyalamak için `--upload-s3` ekleyin. Bu seçenekle, bucket yapılandırılmamışsa veya yükleme başarısız olursa komut hata verir. Başarısız bir yüklemeden sonra yerel paket kalır; sunucunun dizinindeki paket listede S3 kopyası olmadan görünür. Yerel veritabanı ve volume yedeklerini de eklemek için `--include-backups` kullanın.

### REST API

- `GET /api/disaster-recovery/backups`: Boyutları, zaman damgaları ve S3 durumuyla felaket kurtarma yedeklerini listeler.
- `POST /api/disaster-recovery/backups`: Zorunlu parola ve isteğe bağlı S3 yüklemesiyle yeni bir şifreli yedek oluşturur.
- `GET /api/disaster-recovery/backups/{id}/download`: `.r3bundle` dosyasını indirir.
- `DELETE /api/disaster-recovery/backups/{id}`: Sunucudaki bir felaket kurtarma yedeğini siler. S3 kopyası kalır.
- `POST /api/disaster-recovery/backups/{id}/restore`: Saklanan bir yedek kimliğinden geri yükleme yapar, ardından sunucu kendini yeniden başlatır.
- `POST /api/disaster-recovery/restore-upload`: `X-Passphrase` başlığıyla yüklenen bir `.r3bundle` paketinden geri yükleme yapar, ardından sunucu kendini yeniden başlatır.
- `GET /api/disaster-recovery/s3/backups`: S3 bucket'ındaki kopyaları en yeniden eskiye listeler.
- `GET /api/disaster-recovery/s3/backups/{id}/download`: S3 bucket'ındaki bir kopyayı indirir.
- `POST /api/disaster-recovery/s3/backups/{id}/restore`: S3 bucket'ındaki bir kopyadan geri yükleme yapar, ardından sunucu kendini yeniden başlatır.
- `DELETE /api/disaster-recovery/s3/backups/{id}`: S3 bucket'ındaki bir kopyayı siler. Sunucudaki paket kalır.

S3 yolları için deploy platformunun açık olması ve yedek ayarlarında bir S3 hedefinin kayıtlı olması gerekir.


## Saklanan veriler

r3v3rs3, ACME kayıtlarını `r3v3rs3.db` veritabanında saklar. Bir kayıt, ACME hesabının private key'ini ve DNS sağlayıcısının kimlik bilgilerini içerir. Bu yüzden r3v3rs3 kaydın tamamını `r3v3rs3.key` ile şifreler. Veritabanının kopyası tek başına bu bilgileri vermez. Yönetim API'si ve WebUI kimlik bilgilerini hiçbir zaman döndürmez. ACME listesi yalnız sağlayıcının adını gösterir, örneğin `Let's Encrypt (DNS-01, Cloudflare)`.

3.10.2 ve önceki sürümler kayıtları düz metin olarak saklar. Daha yeni bir sürüm ilk açılışında kayıtları şifreler ve düz metni veritabanı dosyasından siler. Bu açılıştan sonra eski bir sürüm kayıtları okuyamaz ve başlamaz. Eski bir sürüme dönmek için güncellemeden önce oluşturduğunuz bir [felaket kurtarma yedeğini](#felaket-kurtarma-sifreli-platform-yedekleri-s3) geri yükleyin.

Sunucu bir kaydı açamazsa, örneğin `r3v3rs3.key` başka bir sunucuya aitse, o kayıt olmadan başlar. Kayıt veritabanında kalır. Sunucu, kaydın id'sini ve nedeni sunucu log'una yazar.

ACME kayıtlarını WebUI'dan, `r3 acme create` ile veya `POST /api/acme` ile oluşturun. r3v3rs3, ACME hesabını kayıt eklendiğinde oluşturur. Yeni bir kaydın JSON'u şöyle görünür:

```json
{
  "server_url": "https://acme-v02.api.letsencrypt.org/directory",
  "contacts": ["mailto:admin@example.com"],
  "provider": "Let's Encrypt",
  "renewal_days": 60,
  "identifiers": ["example.com", "*.example.com"],
  "challenge_type": "dns-01",
  "dns_provider": {
    "provider": "cloudflare",
    "api_token": "<Cloudflare API token>"
  }
}
```

`dns_provider` altındaki `provider` değeri `cloudflare`, `route53`, `digitalocean`, `hetzner`, `linode`, `vultr`, `gandi`, `desec`, `porkbun`, `ovh`, `azure`, `google_cloud`, `webhook`, `exec` veya `rfc2136` olabilir. Route 53, `api_token` yerine `access_key_id` ve `secret_access_key` kullanır. Porkbun, `api_key` ve `secret_api_key` kullanır. OVHcloud, `endpoint`, `application_key`, `application_secret` ve `consumer_key` kullanır. Azure DNS, `tenant_id`, `client_id`, `client_secret` ve `subscription_id` kullanır. Google Cloud DNS, `service_account_key` ve isteğe bağlı `project_id` kullanır. Webhook, `url` ve isteğe bağlı `token` kullanır. Exec, `program` kullanır. RFC 2136; `server`, isteğe bağlı `zone`, `key_name`, `key_algorithm` ve `key_secret` kullanır. Vultr API key'i `api_token` alanına yazılır.


## Yapılandırma dosyaları

Yapılandırma dizinini `R3V3RS3_CONFIG_DIR` ortam değişkeni veya `--config-dir` komut satırı seçeneği belirler. `install.sh`, yalnız servis hesabının açabildiği `/etc/r3v3rs3` dizinini kullanır. Dizin belirtilmezse r3v3rs3, `$XDG_CONFIG_HOME/r3v3rs3` veya `$HOME/.config/r3v3rs3` dizinini kullanır.

Dizinde şu dosyalar bulunur:

| Yol                                                 | İçerik                                                                                              |
|-----------------------------------------------------|-----------------------------------------------------------------------------------------------------|
| `r3v3rs3.db`                                        | Ayarlar ve sunucunun diğer bütün verileri. SQLite, yanında `-wal` ve `-shm` dosyalarını tutar       |
| `r3v3rs3.key`                                       | Ana şifreleme anahtarı. Veritabanındaki şifreli değerler bu anahtar olmadan açılmaz                 |
| `r3v3rs3.key.old`                                   | Son [anahtar yenilemeden](@/reference/platform.tr.md#anahtar-rotasyonu-key-rotation) önceki anahtar |
| `r3v3rs3.key.new`                                   | Bitmemiş bir yenilemenin yeni anahtarı. Yenilemenin son adımı bu dosyayı yeniden adlandırır         |
| `certs/`                                            | Sertifikalar ve private key'leri                                                                    |
| `cdn-ranges.json`, `app-store.json`, `engines.json` | İndirilen kataloglar                                                                                |
| `backups/`                                          | Platformdaki veritabanlarının ve volume'lerin yedekleri                                             |
| `disaster-recovery/`                                | Felaket kurtarma yedekleri                                                                          |
| `compose/`                                          | Compose uygulamalarının dosyaları                                                                   |

Bu dosyaları elle düzenlemeyin. Ayarları WebUI, `r3` CLI, MCP veya API ile değiştirin.
