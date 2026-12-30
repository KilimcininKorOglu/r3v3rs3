+++
title = "Deploy platformu"
aliases = ["/tr/platform/"]
description = "Container image'larını deploy edin ve alan adlarını r3v3rs3 üzerinden yönlendirin"
weight = 6
+++

# Deploy platformu

Deploy platformu, uygulamaları r3v3rs3 sunucusunun veya r3v3rs3 agent'ı çalıştıran uzak bir sunucunun Docker Engine'inde container olarak çalıştırır ve alan adlarını r3v3rs3 proxy'leri üzerinden yönlendirir. Yeni bir deployment, çalışan container'ın yanında başlar. Proxy yeni container'a ancak container sağlık kontrolünden geçince geçer.

Platform geliştirme aşamasındadır. Bu sürüm, WebUI veya yönetim API'si üzerinden yerel Docker Engine'e ya da bir [agent hedefine](#agent-hedefleri) registry'deki hazır bir image'ı deploy eder, bir Git reposundaki Dockerfile ile image'ı build eder veya bir Git reposundaki Docker Compose dosyasını başlatır.

## Platformu açma

Web panelinin ayarlar sayfasında bir **Deployment Platform** kartı vardır. Bu kart platformu sunucu çalışırken açar ve kapatır, Docker Engine adresini ve uygulamalara hizmet veren portları tutar. Sidebar, platform kapalıyken platform sayfalarını göstermez.

`config.toml` bölümü katılımsız kurulumlar için yerinde kalır ve sunucu başlangıçta onu okur:

```toml
[platform]
enabled = true
docker = "unix:///var/run/docker.sock"
proxy_ports = ["http", "https"]
acme = "bcd-fgh"
agent_port = 9443
agent_host = "master.example.com"
```

| Key           | Varsayılan                    | Açıklama                                                                                                                                                                                                                                  |
|---------------|-------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `enabled`     | `false`                       | Platformu başlatır.                                                                                                                                                                                                                       |
| `docker`      | `unix:///var/run/docker.sock` | Docker Engine API'si: bir Unix socket'i veya düz TCP. TLS desteklenmez.                                                                                                                                                                   |
| `proxy_ports` | boş                           | Kendi portlarını seçmeyen bir uygulamayı sunan portların adları veya id'leri, örneğin HTTP portu ve HTTPS portu. Bu liste de boşsa böyle bir uygulama tüm HTTP ve HTTPS portlarını alır.                                                  |
| `acme`        | yok                           | Uygulamaların alan adlarına sertifika sipariş eden ACME kaydının id'si. Bu değer yoksa uygulamalar sertifika almaz. Ayarlar kartı bu değeri korur; kayıtları ACME sayfası yönetir.                                                        |
| `agent_port`  | yok                           | Uzak sunuculardaki agent'ların bağlandığı TCP portu. Sunucu bu portu bütün IPv4 adreslerinde dinler. Bu değer yoksa sunucu hiçbir agent'ı kabul etmez. [Agent hedefleri](#agent-hedefleri) bölümüne bakın. Ayarlar kartı bu değeri korur. |
| `agent_host`  | yok                           | **Hedefler** sayfasındaki agent komutlarında bu sunucunun host adı veya adresi. Bu değer yoksa sayfa kendi adresindeki host adını kullanır. Ayarlar kartı bu değeri korur.                                                                |

Ayar kartı `enabled`, `docker` ve `proxy_ports` değerlerini değiştirir; değişiklik sunucu yeniden başlatılmadan geçerli olur. Bunun için platform yeniden başlar ve süren işlerini en çok 5 saniye bekler. Bu sırada siteler ve panelin diğer sayfaları çalışmaya devam eder. Kaydetme isteği ve platform sayfalarının istekleri, yeni platform açılınca yanıtlanır. `acme`, `agent_port` ve `agent_host` değerleri kartta korunur, ama kart onları düzenlemez.

Platform ilk başlangıçta yapılandırma dizininde iki temel dosya oluşturur:

- `r3v3rs3.db`: tüm sunucu yapılandırmasıyla birlikte uygulamaları, ortam değişkenlerini, deployment'ları, hedefleri ve Git sağlayıcı bağlantılarını saklayan birleşik SQLite veritabanı.
- `r3v3rs3.key`: ortam değişkenlerinin değerlerini, uygulamaların Git token'larını ve webhook secret'larını, Git sağlayıcı bağlantılarının client secret'larını, private key'lerini ve token'larını, DNS kimlik bilgilerini ve ACME kayıtlarını şifreleyen anahtar. Dosya modu `0600` olur. Bu dosyanın yedeğini `r3v3rs3.db` yedeğinin yanında saklayın, çünkü şifreli değerler bu anahtar olmadan açılamaz.

#### Anahtar Rotasyonu (Key Rotation)

Platform anahtarını yenilemek için **Ayarlar** sayfasındaki **Deployment Platform** kartında **Platform Şifreleme Anahtarını Döndür** butonuna tıklayın, CLI'da `r3 platform rotate-key` çalıştırın veya `POST /api/platform/key/rotate` isteği gönderin. Bu işlem yeni bir 256-bit AES anahtarı oluşturur ve `r3v3rs3.db` içindeki bütün secret'ları tek bir transaction'da bu anahtarla yeniden şifreler. Her deployment'ın sakladığı ortam değişkeni kopyası da buna dahildir. Bu yüzden eski bir deployment'a rollback veya redeploy, kaç yenileme yapılırsa yapılsın değişkenlerini açar. Ardından yeni anahtar `r3v3rs3.key` dosyasında, önceki anahtar `r3v3rs3.key.old` dosyasında durur. İki dosyanın modu da `0600` olur.

Yarıda kalan bir yenileme, örneğin sunucu çöktüğünde, hiçbir secret'ı kaybettirmez. Yeni anahtar `r3v3rs3.key.new` dosyasında bekler. Platformun bir sonraki açılışı veya bir sonraki yenileme işlemi bu anahtarla tamamlar. Bu dosyayı silmeyin.

Sunucu platformun bir secret'ını, örneğin bir ortam değişkenini veya registry parolasını açamazsa yenileme hata verir ve hiçbir şeyi değiştirmez. Sunucu log'u tablonun ve secret'ın adını yazar. Secret'ı yeniden kaydedin veya silin, ardından anahtarı yeniden yenileyin. Açılmayan bir DNS kimlik bilgisi veya ACME kaydı yenilemeyi durdurmaz. Değeri aynı kalır ve sunucu log'u adını yazar.

Docker socket'ine erişim, host üzerinde root erişimine eşittir. Platformu yalnız r3v3rs3'ün her container'ı yönetebileceği bir sunucuda açın.

## Projeler ve Ortamlar

Uygulamalar ve veritabanları, **Projeler** (örn. *E-Ticaret*, *Faturalandırma*, *Analitik*) ve alt kademedeki **Ortamlar** (örn. *Production*, *Staging*, *Development*) altında organize edilebilir. Bu hiyerarşi hem düzenli bir yönetim hem de ortam düzeyinde paylaşılan yapılandırma desteği sunar:

- **Projeler**: Üst düzey organizasyon kapsayıcılarıdır. Bir proje oluşturulduğunda varsayılan olarak bir `production` ortamı oluşturulur; istenirse virgülle ayrılarak özel varsayılan ortamlar da tanımlanabilir.
- **Ortamlar**: Bir proje altındaki yalıtılmış dağıtım katmanlarıdır. Her ortam kendi uygulamalarını, veritabanlarını ve paylaşılan ortak ortam değişkenlerini barındırır.
- **Ortam Değişkenleri**: Bir ortam, ortak anahtar-değer yapılandırmaları ve gizli değişkenler (secret) tanımlayabilir. Bu ortamda çalışan tüm uygulamalar söz konusu değişkenleri otomatik olarak miras alır.
- **Miras Alma & Öncelik Sıralaması**: Dağıtım sırasında ortam değişkenleri katı bir öncelik sırasıyla birleştirilir (bkz. [Ortam değişkenleri](#ortam-degiskenleri)).
- **Bağımsız Uygulamalar**: Uygulamalar ve veritabanları projesiz (bağımsız, `project_id: null`) kalabilir veya oluşturulurken/güncellenirken herhangi bir proje ve ortama atanabilir.
- **WebUI Filtreleme**: Uygulamalar ve Veritabanları kontrol panelleri, kaynakları proje ve ortama göre filtrelemeyi ve mevcut katmanlarını rozetlerle göstermeyi destekler.

### Ortamlar Arası Konfigürasyon ve Gizli Anahtar Eşitleme (Cross-Environment Sync)

r3v3rs3, dağıtım katmanları arasında (örn. *Staging* -> *Production* veya *Development* -> *Staging*) ortam değişkenlerini ve gizli anahtarları kolayca yönetmek için yerleşik görsel diff karşılaştırması ve kriptografik secret senkronizasyonu sunar:

- **Görsel Diff Karşılaştırması**: Bir proje altındaki herhangi iki ortam arasındaki değişkenleri ve gizli anahtarları yan yana karşılaştıran detaylı analiz görünümü.
- **Fark Analizi ve Durum Göstergeleri**:
  - `Aynı (Identical)`: Anahtar ve değer (veya gizlilik durumu) her iki ortamda da birebir eşleşir.
  - `Farklı Değer (Different)`: Anahtar her iki ortamda da mevcuttur ancak değerleri veya gizlilik bayrakları farklıdır.
  - `Hedefte Eksik (Missing in Target)`: Anahtar kaynak ortamda tanımlıdır ancak hedef ortamda mevcut değildir.
  - `Kaynakta Eksik (Missing in Source)`: Anahtar hedef ortamda tanımlıdır ancak kaynak ortamda mevcut değildir.
- **Tek Tıkla Eşitleme Seçenekleri**:
  - **Eksik Değişkenleri Eşitle** (`sync_missing`): Kaynak ortamda bulunan ancak hedef ortamda henüz tanımlanmamış tüm değişken ve gizli anahtarları tek tıkla kopyalar; hedef ortamdaki mevcut değişkenlere dokunmaz.
  - **Tümünü Klonla (Üzerine Yaz)** (`clone_all`): Hedef ortamdaki tüm değişkenlerin üzerine kaynak ortamın tam bir kopyasını yazar.
  - **Tekil Anahtar Eşitleme** (`selected_keys`): Tablodaki herhangi bir değişkeni satır bazında tek tıkla hedefe eşitler.
- **Kriptografik Yalıtım & Sıfır Sızıntılı Gizli Anahtarlar**: Gizli anahtarlar (secrets) tarayıcıya veya API yanıtlarına asla açık metin olarak dönmez. Ortamlar arasında bir gizli anahtar eşitlenirken, sunucu değeri yalnızca kendi belleğinde çözer ve derhal hedef ortamın İlişkili Kimliği Doğrulanmış Verisi (`env_aad(target_env_id, key)`) ile yeniden mühürler (re-seal). Bu sayede hedef ortam anahtarı güvenle kullanırken, veritabanı satırları arası yetkisiz kopyalama saldırıları engellenir.
- **Admin API**:
  - `GET /api/projects/{id}/environments/{source_id}/diff/{target_id}`: İki ortamı karşılaştıran `EnvironmentDiffReport` nesnesini döner.
  - `POST /api/projects/{id}/environments/sync`: `EnvironmentSyncRequest` (`source_env_id`, `target_env_id`, `mode`, `keys`) gövdesini alarak eşitlemeyi gerçekleştirir ve `EnvironmentSyncReport` döner.

## Uygulamalar

Bir uygulama bir image'ı, container'ın dinlediği portu ve uygulamaya yönlenen alan adlarını belirtir:

```json
{
  "name": "shop",
  "target": "local",
  "spec": {
    "source": {"type": "image", "image": "nginx:1.27"},
    "port": 80,
    "domains": ["shop.example.com"],
    "health_check_path": "/healthz",
    "volumes": [{"volume": "shop-data", "target": "/data"}],
    "restart": "unless-stopped",
    "limits": {"memory_bytes": 268435456, "nano_cpus": 500000000}
  }
}
```

- `target` değeri, r3v3rs3 sunucusunun Docker Engine'i olan `local` veya bir [agent hedefinin](#agent-hedefleri) id'sidir. Bir uygulamanın hedefi ilk deployment'tan sonra değişmez: bir değişiklik `409 app_target_fixed` yanıtını alır.
- `domains` DNS adlarıdır. Wildcard veya IP adresi kabul edilmez, çünkü her alan adı ACME'den bir sertifika alır.
- `canonical_domain` (isteğe bağlı) uygulamanın ana alan adıdır ve `domains` listesinden biri olmalıdır. Uygulamanın başka bir alan adına gelen istek, ana alan adındaki aynı yol ve sorguya tek yönlendirmeyle `301` alır. Ayrıntılar [Ana alan adı](@/reference/proxies.tr.md#ana-alan-adi) bölümündedir. Diğer alan adları sertifikalarını korur. Bir pull request'in preview deployment'ı bu değeri almaz. Uygulama formundaki **Ana alan adı** alanı formdaki alan adlarını listeler. Artık bu listede olmayan bir değer kaydedilmez.
- `ports`, uygulamayı sunan portların adları veya id'leridir. Uygulama formundaki **Portlar** ve **Ek Portlar** alanları bunları seçer. `ports` değeri boşsa uygulama `proxy_ports` portlarını alır; o ayar da boşsa tüm HTTP ve HTTPS portlarını alır.
- `health_check_path`, uygulama hazır olduğunda `2xx` veya `3xx` döndüren bir HTTP yoludur. Bu değer yoksa deployment, port bir bağlantıyı kabul edip açık tutana kadar bekler.
- `volumes` adlandırılmış Docker volume'larını bağlar. `"read_only": true` volume'u salt okunur bağlar. Host üzerindeki bir yol bağlanamaz. Image'ın `VOLUME` olarak tanımladığı ve `volumes` içindeki hiçbir girdinin tam olarak o yola bağlamadığı bir yol isimsiz bir volume alır: her yeni container bu yolu yalnızca image'ın dosyalarını tutan yeni bir volume ile başlatır ve r3v3rs3 bu volume'u deployment'ın yerini aldığı container ile birlikte siler. Veri tutan her yolu adlandırılmış bir volume ile bağlayın. Böyle bir container başlatan deployment bu yolları `message` alanına `warning:` önekiyle yazar. Veritabanı uygulaması bu uyarıyı almaz, çünkü r3v3rs3 onun veri dizinini kendisi bağlar.
- `restart` değeri `no`, `on-failure`, `unless-stopped` (varsayılan) veya `always` olur.
- `auto_deploy` (isteğe bağlı, varsayılan `false`), container registry'de yeni bir image tag'i veya güncellenmiş digest tespit edildiğinde otomatik deployment'ı etkinleştirir.
- `bot_blocker` (isteğe bağlı, varsayılan `false`), uygulamanın proxy route'ları için otomatik yapay zeka kazıyıcı ve bot korumasını etkinleştirir.
- `grpc_web` (isteğe bağlı, varsayılan `false`), tarayıcı gRPC istemcileri için gRPC-Web dönüştürme desteğini etkinleştirir.
- `compression` (isteğe bağlı, varsayılan `true`) açıkken uygulamanın proxy'si metin yanıtlarını zstd, br veya gzip ile sıkıştırır. Ayrıntılar [Sıkıştırma](@/reference/proxies.tr.md#sikistirma) bölümündedir. Proxy uygulamaya `Via` header'ı gönderir. Varsayılan `gzip_proxied off` ayarıyla çalışan nginx gibi bir sunucu bu isteği sıkıştırmaz, bu yüzden uygulamanın ayrıca sıkıştırma yapması gerekmez. Uygulamanın zaten sıkıştırdığı yanıt değişmeden geçer. Uygulama formundaki **Sıkıştırma** kutusu bu değeri ayarlar. Bu alan eklenmeden önce kaydedilmiş bir uygulamada alan açıktır ve yeni bir deployment olmadan sıkıştırma yapılır.
- `request_timeout` (isteğe bağlı), uygulamanın proxy'sinin istek timeout'udur. [Upstream timeout'ları](@/reference/proxies.tr.md#upstream-timeout-lari) bölümündeki `timeouts.request` değeriyle aynı şekilde çalışır ve üç süreyi sınırlar: istek gövdesi bittikten sonra yanıt header'larının beklendiği süre, istek gövdesine yeni bir parça gelmeden geçebilecek süre ve bir WebSocket bağlantısından hiç bayt geçmeden geçebilecek süre. Değer `90s` veya `5m` gibi bir süredir. `0s` bu sınırları kaldırır. Değer yoksa proxy `60s` kullanır. Uzun yükleme alan veya geç yanıt veren bir uygulama için bu değeri ayarlayın. Uygulama formundaki **İstek Timeout'u** alanı bu değeri ayarlar. Bir pull request'in preview deployment'ı bu değeri uygulamasından alır.
- `frame_protection` (isteğe bağlı, varsayılan `true`), oluşturulan proxy route'unda varsayılan OWASP anti-framing korumasını (`X-Frame-Options: SAMEORIGIN` ve `Content-Security-Policy: frame-ancestors 'self'`) etkinleştirir. Uygulamanın harici iframe içine gömülmesine izin vermek için `false` olarak ayarlanabilir.

Yalnızca uygulamanın proxy'sini ilgilendiren ayarlar, uygulamayı kaydettiğinizde deployment olmadan hemen uygulanır: `domains`, `canonical_domain`, `ports`, `load_balancing`, `sticky`, `bot_blocker`, `grpc_web`, `compression`, `request_timeout` ve `frame_protection`. r3v3rs3 uygulamayı kaydetmeden önce yeni proxy'yi kontrol eder. Proxy çalışamayacaksa, örneğin `ports` var olmayan bir portun adını içeriyorsa, istek nedeniyle birlikte `400 invalid_container_spec` yanıtını alır. Uygulama eski ayarlarını korur.

Container'ın kullandığı bir ayarın değişikliği sonraki deployment'ta geçerli olur. Image, container portu, sağlık kontrolü yolu, volume'lar ve ortam değişkenleri bu ayarlardandır. Deployment'a kadar uygulamanın genel bakış ve ayarlar sayfalarında **Deploy et** butonlu bir bildirim görünür. Uygulamanın `deploy_needed` alanı `GET /api/apps` ve `GET /api/apps/{id}` yanıtlarında, `list_apps`, `get_app` ve `update_app` MCP araçlarında ve `r3 app get` çıktısında `true` olur. `r3 app list`, **DEPLOY** sütununa `needed` yazar. Çalışan deployment'ı olmayan bir uygulamada değer `false` olur.

Paylaşılan bir değişken grubunda veya bir proje ortamında değişen değer `deploy_needed` alanını `true` yapmaz. Ancak sonraki deployment bu değeri kullanır. Çalışan deployment'ı r3v3rs3 3.9.9 veya daha eski bir sürümde bir tag'den başlatılan uygulamada değer, sonraki deployment'a kadar `true` olur.

### Image Güncellemeleri

Image kaynağı kullanan uygulamalar için r3v3rs3, arka planda container registry'sini (Docker Hub, GitHub Container Registry vb.) periyodik olarak kontrol eder:
- **Registry Tag ve Digest Denetimi**: Mevcut tag için yeni manifest digest'larını veya semver olarak daha yeni sürüm tag'lerini kontrol eder. Registry token istediğinde r3v3rs3 token'ı yalnız bir HTTPS adresinden ister. Bu adres registry'den başka bir host'taysa host'un internete açık olması gerekir.
- **Güncelleme Bildirimleri**: Bir güncelleme bulunduğunda, uygulama listesinde **Güncelleme mevcut** etiketi gösterilir. Uygulama detay sayfasında ise mevcut ve en son sürümleri içeren bir uyarı paneli ve **Güncellemeyi deploy et** butonu yer alır.
- **Otomatik Deploy**: **Güncellemede otomatik deploy** seçeneği açık olduğunda, r3v3rs3 yeni tag çıktığında uygulama tanımını günceller ve deployment'ı otomatik olarak başlatır. Güncelleme yalnız image'ı değiştirir. Registry kontrol edilirken uygulamayı kaydederseniz ayarlarınız korunur. Bu sırada image'ı değişen veya seçeneği kapatılan bir uygulama güncellenmez.
- **Manuel Denetim**: WebUI üzerindeki **Güncellemeleri denetle** butonu veya `POST /api/apps/{id}/check_update` API çağrısı ile anında kontrol yapılabilir.

### Toplu İşlemler

Uygulama, port ve proxy listeleri çoklu seçim kontrollerini destekler:
- Satır onay kutularını kullanarak birden fazla öğeyi seçebilir veya başlık kutusuyla tüm görünür öğeleri işaretleyebilirsiniz.
- Seçilen öğeleri onay alarak toplu silebilirsiniz.
- Birden fazla seçili uygulamayı tek seferde deploy edebilirsiniz.

## App Store

App Store, r3v3rs3'ün tek tıkla kurabileceği uygulamaları listeler. Katalog, [r3v3rs3-apps](https://github.com/KilimcininKorOglu/r3v3rs3-apps) deposunun `app-store.json` dosyasıdır; binary ayrıca gömülü bir kopya taşır, böylece taze kurulum listeyle başlar, ve günde bir kez depodan yenilenir. Sayfadaki **Kataloğu yenile** butonu güncel kataloğu hemen indirir. API kataloğu `GET /api/store` ile okur, `POST /api/store/refresh` ile yeniler.

Bir **image girdisi** uygulamanın image'ını ve portunu taşır. **Kur** butonu o alanlar doldurulmuş app formunu açar; hedefi, alan adlarını ve portları seçip uygulamayı oluşturun. İlk deployment, uygulama oluşturulur oluşturulmaz başlar.

Bir **Compose girdisi**, r3v3rs3-apps deposunun `app-store-compose/` altındaki bir Compose dosyasına işaret eder; böylece kendi veritabanına ihtiyaç duyan bir uygulama da tek tıkla kurulur. Form Compose modunda açılır ve girdi, uygulamanın ihtiyaç duyduğu **Değişkenleri** listeler, örneğin bir veritabanı parolası: formda doldurun, değerler ilk deployment'tan önce uygulamanın ortam değişkenlerine yazılır. Compose app'i düz bir `docker compose` çalıştırmasıyla deploy olur; blue-green geçişi yoktur ve geri alma, eski bir commit'i yeniden deploy etmekle olur.

Katalog başka Compose kaynağı tutmaz: kendi Compose dosyanızı kuran girdi App Store'a değil, [Uygulamalar](#uygulamalar) sayfasına aittir.

### Kategoriler, Arama, Logolar ve Ekran Görüntüleri

App Store, anlık arama ve kategori filtreleme özellikleri sunar:
- **Arama**: Katalog uygulamalarını ada, açıklamaya, konteyner imajına veya kategoriye göre anında filtreler.
- **Kategoriler**: Uygulamalar *İzleme*, *Güvenlik*, *Geliştirme*, *Üretkenlik*, *Otomasyon*, *Veritabanı*, *Dosyalar*, *Medya*, *Analitik*, *Sosyal* ve *Yönetim* gibi kategorilere ayrılmıştır. Kataloğu filtrelemek için herhangi bir kategori etiketine tıklayabilir veya tüm uygulamaları görmek için **Tümü** seçeneğini seçebilirsiniz.
- **Logolar ve Ekran Görüntüleri**: Her katalog girdisi, doğrudan `r3v3rs3-apps` deposunda barındırılan resmi vektörel/raster logo ikonunu ve yüksek çözünürlüklü arayüz ekran görüntüsü önizlemesini içerir; bu sayede harici bağlantı kopmaları olmadan hızlı ve güvenilir biçimde görüntülenir.

### Katalog Güncellemeleri ve Tek Tıkla Yükseltme

App Store'dan kurulan bir uygulamanın katalogda daha yeni bir sürümü bulunduğunda (örneğin güncellenmiş bir imaj etiketi veya yeni bir Compose yapılandırması), r3v3rs3 uygulamalar listesinde ve uygulama detay sayfasında **Katalogda yeni sürüm var** rozeti gösterir. **Katalog Sürümüne Yükselt** butonuna tıklamak (veya `POST /api/apps/{id}/upgrade-catalog` çağırmak) uygulama yapılandırmasını en son katalog sürümüyle günceller ve hemen yeni sürümle deployment başlatır.

Yükseltme kurulu image'ın ana sürümü içinde kalır: `louislam/uptime-kuma:1` için `louislam/uptime-kuma:1.23` önerilir, `louislam/uptime-kuma:2` önerilmez. `latest` gibi bir tag'i olan image'a image yükseltmesi önerilmez. Yeni bir ana sürüm, yükseltmenin çalıştırmadığı bir veri taşıması gerektirebilir. Bu yüzden katalogdaki yeni bir ana sürüm yalnız yeni kurulumlara gider. Kurulu bir uygulamayı yeni ana sürüme taşımak için önce yedek alın, sonra uygulama ayarlarında image'ı değiştirin. Hiçbir yükseltme önerilmediğinde `POST /api/apps/{id}/upgrade-catalog` `404 id_not_found` döner.

### Git kaynağı

`git` kaynağı olan bir uygulama, image'ını bir reponun bir branch'inden, reponun Dockerfile'ı ile build eder:

```json
"source": {
  "type": "git",
  "repository": "https://github.com/owner/shop.git",
  "branch": "main",
  "context": ".",
  "dockerfile": "Dockerfile"
}
```

| Alan          | Varsayılan   | Açıklama                                                                                                      |
|---------------|--------------|---------------------------------------------------------------------------------------------------------------|
| `repository`  |              | Kullanıcı adı, parola, sorgu veya fragment içermeyen bir `https://` URL'si.                                   |
| `branch`      | `main`       | Bir branch veya tag.                                                                                          |
| `context`     | `.`          | Docker'ın build context olarak aldığı repo dizini.                                                            |
| `dockerfile`  | `Dockerfile` | `context` dizinine göre Dockerfile yolu.                                                                      |
| `connection`  | yok          | Bir [Git sağlayıcı](#git-saglayicilari) bağlantısının id'si. Bağlantı repoyu clone eder ve webhook'unu kurar. |
| `tag_trigger` | yok          | Push edildiğinde eşleşen etiketleri (tag) otomatik olarak deploy eden etiket kalıbı (örn. `v*`, `release-*`). |

Private bir repo, bir [Git sağlayıcı](#git-saglayicilari) bağlantısı veya uygulamanın erişim token'ını gerektirir. Erişim token'ı örnekleri: reponun içeriğini okuma izni olan bir GitHub fine-grained token'ı, `read_repository` kapsamı olan bir GitLab token'ı veya `read:repository` kapsamı olan bir Gitea token'ı. `PUT /api/apps/{id}/git_token`, `{"token": "..."}` gövdesiyle token'ı ayarlar. `DELETE /api/apps/{id}/git_token` token'ı siler. r3v3rs3 token'ı `r3v3rs3.key` ile şifreler. Yönetim API'si token'ı hiçbir zaman döndürmez, uygulamada yalnız `"git_token_set": true` görünür. r3v3rs3 token'ı, clone sırasında `x-access-token` kullanıcı adıyla HTTP Basic kimlik doğrulaması olarak kullanır. Token URL'de veya komut satırında yer almaz, git'e bir ortam değişkeniyle ulaşır.

r3v3rs3'ü çalıştıran sunucuda `git` binary'si bulunmalıdır. r3v3rs3, `git`'i host'un yapılandırması ve hook'lar olmadan, yalnız HTTPS üzerinden çalıştırır. Build context'inde `.git` dizini yer almaz. Context'teki bir sembolik link link olarak kalır. Bu yüzden bir build, repo dışındaki bir dosyayı okuyamaz. Context en fazla 512 MiB olabilir.

Build context'i `.dockerignore` dosyasının adını verdiği dosyaları almaz. r3v3rs3, Docker CLI gibi, `.dockerignore` adlarını verse bile Dockerfile'ı ve `.dockerignore` dosyasını context'te her zaman tutar. `.dockerignore` en fazla 1 MiB olabilir. Sembolik link ise hedefi repo içinde kalmalıdır, aksi hâlde deployment başarısız olur.

Docker image'ı builder ile build eder. Aynı anda iki build çalışır, diğerleri sırada bekler. Builder, çok aşamalı bir Dockerfile'ın aşamalarını build cache'i olarak saklar. Bu yüzden aynı uygulamanın sonraki build'i daha hızlı biter. `docker image prune` bu cache'i siler.

#### BuildKit ve Derleme Önbellekleri

Git tabanlı uygulamalar derlenirken r3v3rs3, otomatik önbellek bağlama (cache mount) enjeksiyonu ile Docker Buildx / BuildKit derleyicisini destekler:

- **BuildKit ve Derleme Önbelleğini Etkinleştir**: Eski klasik Docker derleyicisi yerine `docker buildx build --load` komutunu çalıştırır.
- **Uzak BuildKit Derleyicisi**: Ağır derleme işlemlerini ana sunucudan dışarı aktarmak için isteğe bağlı olarak harici bir BuildKit daemon uç noktasına (`buildkit.remote_addr`, ör. `tcp://10.0.0.5:1234` veya `unix:///run/buildkit/buildkitd.sock`) bağlanabilir.
- **Otomatik Önbellek Bağlama Şablonları**: r3v3rs3, popüler programlama dilleri ve paket yöneticileri için Dockerfile'ı elle değiştirmeye gerek kalmadan `# syntax=docker/dockerfile:1` ve `--mount=type=cache` yönergelerini `RUN` adımlarına otomatik olarak enjekte eder:
  - `Cargo`: `/usr/local/cargo/registry` ve `/root/.cargo/registry` dizinlerini önbelleğe alır.
  - `Npm` / `Pnpm` / `Yarn`: `/root/.npm`, `/root/.pnpm-store` ve `/usr/local/share/.cache/yarn` dizinlerini önbelleğe alır.
  - `Go`: `/go/pkg/mod` ve `/root/.cache/go-build` dizinlerini önbelleğe alır.
  - `Pip`: `/root/.cache/pip` dizinini önbelleğe alır.
  - `Maven` / `Gradle`: `/root/.m2` ve `/root/.gradle` dizinlerini önbelleğe alır.
- **Özel Önbellek Bağlamaları**: Konteyner içinde satır başına özel hedef dizin yolları belirleyebilirsiniz.
- **Dış Önbellek Desteği**: Katmanların birden çok sunucu veya CI çalıştırmasında yeniden kullanılabilmesi için `cache_from` ve `cache_to` parametrelerini (ör. `type=registry,ref=myregistry/app:cache,mode=max` veya `type=local,src=...`) yapılandırabilirsiniz.

BuildKit build'i uygulamanın target'ının host'unda çalışır: yerel target için sunucuda, agent target'ı için agent host'unda. Agent target'ı agent'ta r3v3rs3 3.3.1 veya daha yeni bir sürüm ister. Daha eski bir agent deployment'ı, agent'ı yükseltmeyi söyleyen bir mesajla başarısız yapar. Host'ta buildx plugin'i olan `docker` binary'si bulunmalıdır.

BuildKit build'i başarısız olursa deployment, buildx çıktısının sonuyla başarısız olur. r3v3rs3 klasik builder'a geri dönmez, çünkü klasik builder Dockerfile'ın BuildKit yönergelerini reddeder.

buildx durumunu `docker` CLI'nın config dizininde tutar, varsayılan olarak `~/.docker`. `install.sh` ile kurulan r3-server servisi yazılabilir bir home dizini olmayan `r3v3rs3` kullanıcısıyla çalışır. `~/.docker` oluşturulamıyorsa ve DOCKER_CONFIG tanımlı değilse r3v3rs3, CLI'ya config dizinindeki `docker` dizinini (agent'ta data dizinindeki `docker` dizinini) `0700` moduyla verir. Compose uygulamaları da aynı dizini kullanır.

### Compose kaynağı

`compose` kaynağı olan bir uygulama, bir reponun bir branch'indeki Docker Compose dosyasını başlatır:

```json
"source": {
  "type": "compose",
  "repository": "https://github.com/owner/shop.git",
  "branch": "main",
  "file": "deploy/compose.yaml",
  "service": "web"
}
```

| Alan          | Varsayılan                                                                                             | Açıklama                                                                                                          |
|---------------|--------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------|
| `repository`  |                                                                                                        | Git kaynağındaki gibi bir `https://` URL'si. Private bir repoyu bağlantı veya uygulamanın Git token'ı clone eder. |
| `branch`      | `main`                                                                                                 | Bir branch veya tag.                                                                                              |
| `file`        | `compose.yaml`, `compose.yml`, `docker-compose.yaml` ve `docker-compose.yml` dosyalarından ilk bulunan | Reponun köküne göre Compose dosyası. Dosyadaki göreli yollar dosyanın kendi dizinine göre çözülür.                |
| `service`     |                                                                                                        | Alan adına gelen istekleri `port` üzerinde alan servis. Servis adı küçük harf, rakam ve `_.-` içerir.             |
| `connection`  | yok                                                                                                    | Git kaynağındaki gibi bir [Git sağlayıcı](#git-saglayicilari) bağlantısının id'si.                                |
| `tag_trigger` | yok                                                                                                    | Push edildiğinde eşleşen etiketleri (tag) otomatik olarak deploy eden etiket kalıbı (örn. `v*`, `release-*`).     |

Sunucuda `git` binary'si ve Compose eklentisi olan `docker` binary'si bulunmalıdır. r3v3rs3, `docker compose` komutunu `r3v3rs3-<app id>` Compose projesiyle çalıştırır ve `service` servisi için şu ayarları yapan bir dosya ekler:

- `r3v3rs3-<app id>-<deployment id>` container adı ve platformun etiketleri,
- tek bir dışarı açılmış port: `127.0.0.1` üzerindeki boş bir porta `port`. Bu port, Compose dosyasındaki servisin `ports` değerinin yerini alır.
- uygulamanın ortam değişkenleri. Dosya yalnız key'leri içerir. `docker compose` değerleri kendi ortamından okur, bu yüzden hiçbir değer diske yazılmaz. Aynı değerler Compose dosyasındaki `${VARIABLE}` referanslarını da doldurur. PATH, HOME, DOCKER_CONFIG ve DOCKER_HOST adları `docker` binary'sine aittir. Bu adlardan birini kullanan uygulamanın deployment'ı başarısız olur.

Compose dosyasındaki başka bir servis port dışarı açamaz, çünkü dışarı açılmış bir port r3v3rs3'ü atlar. Böyle bir port içeren Compose dosyası, hiçbir servis başlamadan deployment'ı başarısız yapar. Hata mesajı servisin adını verir. Servisler birbirine projenin ağı üzerinden ulaşır.

Compose uygulaması `volumes`, `restart` ve `limits` ayarlarını Compose dosyasında yapar. Bu yüzden uygulama tanımı bu alanları kabul etmez. `service` servisi tek bir container olarak çalışır, çünkü bir container adı vardır.

Compose deployment'ı `service` servisini yeniden oluşturur: Docker yeni container başlamadan önce eskisini durdurur. Bu yüzden uygulama, yeni container sağlık kontrolünden geçene kadar yanıt vermez. Deployment bundan sonra başarısız olursa veya iptal edilirse r3v3rs3, önceki Compose deployment'ının servislerini yeniden başlatır. Önceki bir Compose deployment'ı yoksa başarısız deployment yeni container'ını log'u için saklar, iptal edilen deployment'ın servisleri ise silinir. Çalışan deployment'ın checkout'u yapılandırma dizinindeki `compose/<app id>/` altında kalır, çünkü Compose dosyasındaki bir bind mount onu okuyabilir.

Trafik servisi host ağında (`network_mode: host`) çalışabilir. Örneğin istemcinin gerçek adresini görmesi gereken bir TURN sunucusu böyle çalışır. Docker böyle bir container'ın hiçbir portunu publish etmez. Bu yüzden r3v3rs3 uygulama portunu doğrudan sunucunun `127.0.0.1` adresinde kontrol eder ve oraya yönlendirir. Servis host'un bu portunu dinlemelidir. Bu yalnız yerel hedefte çalışır: agent hedefi yalnız publish edilen portlar için forwarder açar. Bu yüzden agent üzerindeki host ağı servisi sağlık kontrolünden geçemez.

r3v3rs3, Compose dosyasının diğer ayarlarını denetlemez. Bir Compose dosyası host üzerindeki bir yolu bağlayabilir, privileged container çalıştırabilir veya host'un ağını kullanabilir. Bu yüzden uygulama düzenleyebilen her hesap, bu yolla host'u ele geçirebilir. Edit iznini yalnız buna yetkisi olan hesaplara verin.

#### Compose Servis Düzeyinde Sağlık ve Loglar

Birden fazla servisten oluşan Compose uygulamalarında:
- **Servisler Kartı**: Uygulama detay sayfası, Compose projesindeki her bir servis konteynerini listeleyen bir **Servisler** kartı gösterir; konteyner adı, çalışma durumu (`running` veya `exited`), sağlık kontrolü durumu (`Sağlıklı`, `Başlatılıyor`, `Sağlıksız` veya `Yok`) ve durmuşsa çıkış kodunu içerir.
- **Servis Bazlı Loglar**: Uygulamanın **Log** sayfasında yer alan **Servis** seçici menüsü, ana trafik servisinin yanı sıra Compose projesindeki herhangi bir servisin loglarını ayrı ayrı izlemeyi sağlar. Hem statik log alımı (`GET /api/apps/{id}/logs?service=<isim>`) hem de canlı WebSocket log akışı (`GET /api/apps/{id}/logs/live?service=<isim>`) servis filtresini destekler.
- **API**: Servis konteynerlerinin listesi ve sağlık durumları doğrudan `GET /api/apps/{id}/services` üzerinden sorgulanabilir.

#### Compose Mimari Topolojisi ve Servis Bağımlılık Grafiği

Docker Compose uygulamaları için r3v3rs3, etkileşimli bir SVG mimari görselleştiricisi ve servis bağımlılık grafiği sunar:

- **Etkileşimli Mimari Grafiği**: Tanımlanan tüm servisleri, ağları ve kalıcı birimleri (volumes) bağımlılık hiyerarşisine göre dizilmiş görsel kartlar halinde sunar.
- **Bağımlılık ve İlişki Bağlantıları**:
  - `depends_on`: Servislerin başlama ve çalışma bağımlılıklarını gösteren mavi yönlü bezier okları; sağlık koşulu etiketleriyle (`healthy`, `started`, `completed`) birlikte gösterilir.
  - `networks`: Konteynerlerin dahil olduğu ortak ağları gösteren kesikli camgöbeği (cyan) bağlantılar.
  - `volumes`: Kalıcı birim ve host bağlamalarını (bind mount) gösteren noktalı mor bağlantılar; erişim modları (`ro`/`rw`) ve hedef bağlama yolları ile gösterilir.
- **Gerçek Zamanlı Sağlık ve Çalışma Durumu**: Düğümler anlık çalışma durumunu renkli göstergelerle yansıtır: çalışan ve sağlıklı servisler için yeşil, başlatılanlar için sarı/kehribar, durdurulmuş veya sağlıksız servisler için kırmızı. Dış alan adı trafiğini karşılayan ana giriş servisi özel mavi yönlendirme rozetiyle vurgulanır.
- **Düğüm İnceleyici Paneli**: Herhangi bir düğüme tıklandığında imaj etiketleri, port eşlemeleri, çevre değişkeni sayısı, yeniden başlatma politikası, konteyner adı ve bağlı tüm alt/üst servis ilişkilerini özetleyen detaylı bir inceleme çekmecesi açılır.
- **Filtreleme ve Yakınlaştırma**: Düğüm türüne göre anında filtreleme (Tümü, Servisler, Ağlar, Birimler) ve ölçeklenebilir yakınlaştırma/uzaklaştırma kontrolleri sunar.
- **Compose Editöründe Canlı Önizleme**: Görsel Compose YAML editöründe yer alan **Mimari Grafiği** sekmesi sayesinde şablon seçerken veya YAML yazarken mimari grafiği canlı olarak otomatik çizilir.
- **Grafiğin Kaynağı**: Git reposundan gelen bir uygulamada grafik, çalışan deployment'ın Compose dosyasını gösterir. İlk deployment'tan önce grafik boştur.
- **API**: Mimari topoloji ve bağımlılık grafiği doğrudan `GET /api/apps/{id}/topology` üzerinden sorgulanabilir.

#### Görsel Compose Editörü ve Çevre Değişkeni Tamamlama

WebUI, çok servisli stack'leri yapılandırmayı sezgisel ve hatasız hale getiren görsel bir Docker Compose YAML editörü sunar:

- **Doğrudan (Inline) Compose YAML Desteği**: Uygulamalar harici bir Git deposuna ihtiyaç duymadan doğrudan panel üzerinden girilen Compose YAML (`AppSource::Compose` içindeki `compose_yaml`) ile veya geleneksel Git deposundaki dosya yolu üzerinden dağıtılabilir.
- **Gerçek Zamanlı YAML Sözdizimi Doğrulama**: `yaml_serde` ile güçlendirilen editör, yazım anında YAML yapısını anlık olarak denetler. Girintileme (indentation), anahtar eşleme veya sözdizimi hatalarında ilgili satır sol kenar numarasında kırmızıyla işaretlenir ve anlaşılır hata bildirimi gösterilir.
- **Servis Tespiti ve Tek Tıkla Yönlendirme**: Editör, `services:` altında tanımlanan tüm servisleri otomatik olarak tespit edip etiket olarak listeler. Herhangi bir servis etiketine tıklamak, o servisi dış alan adı trafiğini alan ana yönlendirme servisi olarak ayarlar.
- **Çevre Değişkeni ve Secret Tamamlama**: Uygulamaya, proje ortamına veya çevre gruplarına ait değişkenler ile şifreli gizli anahtarlar (`${DEGISKEN_ADI}`) hızlı ekleme butonları ve sözdizimi tamamlama ile doğrudan YAML içine yerleştirilebilir.
- **Hazır Mimari Şablonları**: Popüler dağıtım mimarileri için tek tıkla yüklenebilen başlangıç şablonları:
  - *Nginx Web Sunucusu* (port yönlendirmeli bağımsız web konteyneri).
  - *Node.js + PostgreSQL* (kalıcı veritabanına bağlı API servisi).
  - *Python + Redis* (önbellek ve kuyruk mimarisi).
  - *WordPress + MySQL* (veritabanı arka uçlu eksiksiz CMS).
- **Sözdizimi Önizleme**: Etkileşimli düzenleme modu ile anahtarları, değerleri ve değişken referanslarını renklendiren sözdizimi önizleme modu arasında geçiş yapılabilir.

### Ortam değişkenleri

`PUT /api/apps/{id}/env` bir uygulamanın ortam değişkenlerini değiştirir. `"secret": true` olan bir değişkenin değeri yönetim API'sinden bir daha çıkmaz: API değişkeni değeri olmadan döndürür, değersiz bir güncelleme de mevcut değeri korur. r3v3rs3 her değeri `r3v3rs3.key` ile şifreler ve yalnız bir container başlarken açar.

#### Git Tabanlı Yapılandırma

Bir uygulama ayrıca deployment sırasında ortam değişkenlerini doğrudan bir Git deposundaki `.env` dosyasından yükleyebilir:

- Uygulama formunda **Yapılandırma Dosya Yolu** alanını belirtin (ör. `.env` veya `config/production.env`) veya `AppSpec` içinde `git_config` alanını yapılandırın.
- Git ve Compose uygulamalarında dosya varsayılan olarak uygulamanın kendi depo checkout'undan okunur. İsteğe bağlı olarak özel bir **Yapılandırma Deposu** ve **Yapılandırma Dalı** da belirtilebilir.
- Image uygulamalarında hem depo URL'si hem de dosya yolu belirtilir.
- Dosya; yorum satırları (`#`), tırnak işaretleri ve `export` önekleri dahil standart `.env` biçimini destekler. Satır sonundaki yorum, bir boşluktan veya kapanan tırnaktan sonra gelen `#` ile başlar. Tırnak içindeki `#` değere aittir. Çift tırnak içinde `\n`, `\r`, `\t`, `\"` ve `\\` kaçışları çözülür; tek tırnak içindeki metin olduğu gibi kalır.
- Dosya normal bir dosya olmalı ve en fazla 1 MiB yer kaplamalıdır. Yol, yalnızca hedefi depo içinde kalan bir sembolik bağlantı olabilir. Aksi durumda deployment başarısız olur.
- Panelden tanımlanan açık ortam değişkenleri, Git deposundan yüklenen değişkenleri geçersiz kılar; böylece panelde yönetilen gizli anahtarlar depo varsayılanlarına göre öncelik kazanır.

#### Çevre Değişkeni Grupları

Çevre değişkeni grupları, birden fazla uygulama tarafından paylaşılan yeniden kullanılabilir yapılandırma değişkenleri ve secret setlerini tek merkezden yönetmenizi sağlar:

- Grupları WebUI'da **Platform -> Çevre Grupları** altından veya `/api/env-groups` üzerinden yönetin.
- Her grup benzersiz bir ada, isteğe bağlı bir açıklamaya ve isteğe bağlı `"secret": true` gizlemesine sahip anahtar-değer değişkenlerine sahiptir.
- Uygulama formunda, uygulamaya bağlanacak ortam değişkeni gruplarını işaretleyin (`AppSpec` içindeki `env_groups`).
- **Öncelik Sırası**: Deployment sırasında ortam değişkenleri şu sırayla birleştirilir:
  1. Git deposundan yüklenen temel `.env` dosyası (`git_config` belirtildiğinde).
  2. Bağlı çevre değişkeni grupları (`env_groups` sırasına göre; sonraki gruplar öncekileri geçersiz kılar).
  3. Proje Ortamı düzeyinde tanımlanan paylaşılan ortam değişkenleri (`/api/projects/{project_id}/environments/{environment_id}/env`).
  4. Doğrudan uygulama üzerinde tanımlanan uygulamaya özel değişkenler (grup ve ortam tanımlarını geçersiz kılar).
  5. Bağlı veritabanı bağlantı değişkenleri (ör. `DATABASE_URL`).
- Çevre değişkeni gruplarındaki gizli değişkenler platform anahtarlarıyla şifrelenir ve anahtar rotasyonu (`POST /api/platform/key/rotate`) sırasında otomatik olarak yeniden mühürlenir.
- Aktif bir uygulamaya bağlı olan bir çevre değişkeni grubu silinemez.

#### Compose .env Şablon Çözümleyici & Otomatik Secret Üretici

App Store kataloğundan veya harici Git repolarından Compose uygulamaları dağıtırken ilk secret ve veritabanı kimlik bilgilerini (`POSTGRES_PASSWORD`, `APP_KEY`, `JWT_SECRET`, `ADMIN_PASSWORD`) ayarlamak gerekir. r3v3rs3 otomatik bir şablon çözümleyici ve kriptografik rastgele secret üretici motoru sunar:

- **Kalıp Eşleştirme**: `_PASSWORD`, `_SECRET`, `_KEY`, `_TOKEN`, `_SALT`, `_HASH`, `_PASSPHRASE` ile biten veya bilinen kimlik bilgisi adları (`JWT_SECRET`, `ROOT_PASSWORD`, `ADMIN_PASSWORD`) içeren değişken adları otomatik olarak secret kabul edilir.
- **Akıllı Yer Tutucu Algılama**: Boş bırakılan veya yaygın şablon yer tutucuları (`changeme`, `replace_me`, `your_secret_here`, `<secret>`, `TODO`, `""`) içeren değerler tespit edilerek üretilir; önceden girilmiş geçerli değerler korunur. Kayıtlı değeri olan bir secret, `--save` ile de değerini korur; yanıt kaydedilen secret'ların değerlerini maskeler.
- **Kriptografik Güvenlik**: Parolalar için shell ve YAML karakter kaçırma sorunlarına yol açmayan 32 karakterlik alfasayısal dizgiler (~190 bit entropi) üretilir. Anahtarlar, token'lar ve hash'ler için 64 karakterlik küçük harfli hex dizgileri (256 bit entropi) oluşturulur.
- **WebUI Tek Tıkla Otomatik Doldurma**:
  - App Store kurulum formunda, ilk dağıtıma başlamadan önce boş secret alanlarını tek tıkla doldurmak için **Eksik Gizli Değerleri Otomatik Doldur** (`apps.store_env_generate_secrets`) butonuna tıklanabilir.
  - Uygulama detay sayfasındaki **Ortam değişkenleri** sekmesinde (`/apps/{id}/env`), eksik secret değerlerini kaydedilmeden önce form alanlarına yerleştirmek için **Eksik Gizli Değerleri Otomatik Doldur** (`apps.env_generate_secrets`) butonu kullanılır.
- **CLI ve MCP Yönetimi**:
  - CLI: `r3 app generate-env-secrets <APP_ID> [--save] [--overwrite]` ve `r3 app resolve-compose-env-template [--template <STR>] [--file <PATH>] [--overwrite]`.
  - MCP: `generate_app_env_secrets` ve `resolve_compose_env_template`.
  - REST API: `POST /api/apps/{id}/env/generate` ve `POST /api/compose/env/generate`.

## Veritabanları

**Veritabanları** sayfası bir motorun veritabanını tek tıkla kurar. Motorlar PostgreSQL 17 ve 18, MariaDB 11, 12 ve 13, MySQL 9, MongoDB 8 ve 9 ve Redis 8'dir; her birinin image tag'i bir sürüme sabitlenmiştir. Engine kataloğu, [r3v3rs3-apps](https://github.com/KilimcininKorOglu/r3v3rs3-apps) deposunun `engines.json` dosyasıdır; binary ayrıca gömülü bir kopya taşır ve günde bir kez depodan yenilenir. Sayfadaki **Kataloğu yenile** butonu güncel kataloğu hemen indirir; API ise `POST /api/databases/engines/refresh` ile yeniler.

**Veritabanı ekle** bir motor, bir sürüm, bir ad ve isteğe bağlı olarak bir `127.0.0.1` portu alır. İsteğe bağlı **Bellek Sınırı (MB)**, **Swap Sınırı (MB)** ve **CPU Sınırı** alanları kurulum anında container kaynak sınırlandırmalarını (throttling) belirlemeyi sağlar. Port boş bırakılırsa sunucu oluşturma anında boş bir port alır ve veritabanı o portu sonradan da korur: bir veritabanının her deployment'ı portunu aynı adrese yayınlar; bir uygulamadan farklı olarak adres değişmez. Oluşturma, local target'ta sürümün image'ıyla, motorun verileri için bir named volume ile (`<ad>-data`; böylece aynı sürümden iki veritabanı bile verisini ayrı tutar) ve 32 hex karakterli üretilmiş bir parolayı secret ortam değişkeni olarak taşıyan bir app yaratır. İlk deployment hemen başlar.

Engine kataloğu bir veritabanının çalıştırdığı sürümden sonra gelen bir sürüm sunduğunda liste o veritabanını **Güncelleme mevcut** ile işaretler. İpucu iki image tag'ini gösterir. Image app'lerinin saat başı çalışan registry kontrolü veritabanlarına uygulanmaz ve `POST /api/apps/{id}/check_update` bir veritabanı için isteği reddeder. Panel bir veritabanını yeni bir ana sürüme taşımaz: çoğu motorun veri dizini ana sürüme bağlıdır ve geçiş için bir veri taşıması gerekir (örneğin `pg_upgrade` veya dump ve restore). **Uygulamalar** sayfası ve `GET /api/apps` veritabanlarını listelemez.

Volume, container'ın içinde image tag'inin veri dizinine bağlanır. Katalog her motora bir `data_path` verir ve verisini başka bir dizinde tutan tag'lerin dizinini `version_data_paths` içinde verir: PostgreSQL 18 verisini `/var/lib/postgresql` dizininde tutar ve PostgreSQL 17'nin dizini olan `/var/lib/postgresql/data` üzerindeki bir volume ile başlamayı reddeder. Yedekleme, geri yükleme, klonlama ve zaman noktası dalları veritabanının çalıştırdığı tag'in dizinini okur.

Yanıt parolayı ve bağlantı dizesini gösterir. Admin yetkisi olan bir hesap onları sonradan yeniden okuyabilir (bkz. [Veritabanı Bağlantı Bilgileri ve Parolalar](#veritabani-baglanti-bilgileri-ve-parolalar)). Panel her veritabanını motoru, portu ve parolasız bağlantısıyla listeler. Veritabanı r3v3rs3 sunucusunun `127.0.0.1` adresini dinler; yalnız bu sunucudaki uygulamalar ve sunucunun kendi programları ulaşır: bir veritabanının alan adı ve proxy'si yoktur ve satırındaki **Sil** app'i kaldırırken verilerin olduğu volume kalır. Redis, `default` kullanıcısı için üretilmiş bir parolayı `REDIS_PASSWORD` olarak alır. Container bu parolayı ortam değişkeninden `redis-server --requirepass` komutuna verir, bu yüzden parolası olmayan bir istemci `NOAUTH` yanıtı alır. Bu paroladan önce oluşturulan bir Redis, Admin hesabı ona root parolası verene kadar parolasız yanıt vermeye devam eder (bkz. [Veritabanı Bağlantı Bilgileri ve Parolalar](#veritabani-baglanti-bilgileri-ve-parolalar)).

### Ortak Veritabanı Sunucuları

Projesi olmayan bir veritabanı ortak bir sunucudur: her projenin uygulaması onu kullanabilir. Bağlanan her proje ortamı sunucuda kendi veritabanını ve kendi kullanıcısını alır, böylece bir proje başka bir projenin verisini okuyamaz. Projesi olmayan bir uygulama kendine ait bir veritabanı ve kullanıcı alır. Adlar id'lerden türer, `p_<proje>_<ortam>` ve `a_<uygulama>`; bu yüzden bir projenin adını değiştirmek verisini taşımaz. Bir projeye ait veritabanı aynı proje ortamının uygulamalarına ayrılmış kalır ve onlar eskisi gibi root hesabıyla bağlanır.

Bağlı bir uygulamanın ilk deployment'ı kullanıcıyı ve veritabanını oluşturur ve uygulamaya onların bağlantısını verir (`DATABASE_URL`, `POSTGRES_USER` ve motorun diğer değişkenleri). Kullanıcının parolası üretilir ve platform anahtarıyla mühürlenir; sonraki her deployment aynı parolayı kullanır. PostgreSQL'de sunucu ayrıca PUBLIC'in `postgres` ve `template1` veritabanlarına bağlanma yetkisini kaldırır, bu yüzden bir tenant yalnız kendi veritabanına bağlanır. Komutlar veritabanı container'ının içinde root hesabıyla çalışır: parolaları, çalıştıktan sonra silinen bir script dosyasıyla ve ortam değişkeniyle taşınır, hiçbir zaman komut satırına yazılmaz.

Ortak bir Redis sunucusunda her proje ortamı, yalnız kendi önekiyle başlayan anahtarlara ve kanallara erişen ve sunucu yönetim komutlarını çalıştıramayan bir ACL kullanıcısı alır. Uygulama öneki `REDIS_PREFIX` olarak alır (örneğin `p_abc_def:`) ve her anahtarın başına koymalıdır. Sunucunun `default` kullanıcısı root parolasını ister, bu yüzden kendi hesabı olmayan bir istemci hiçbir anahtara ulaşamaz. Redis kullanıcılarını data volume'ündeki `/data/users.acl` ACL dosyasında tutar, bu yüzden tenant'lar container yeniden başladığında kaybolmaz. İlk başlangıç `default` kullanıcısını root parolasıyla dosyaya yazar. Sonraki başlangıçlar dosyadaki kullanıcıyı korur. Ortak sunucunun her deployment'ı ayrıca tüm tenant'larının kullanıcılarını yeniden kurar. r3v3rs3 3.2.5 veya öncesinin başlattığı bir Redis'in ACL dosyası yoktur. Böyle bir Redis yeniden başlarsa bir sonraki deployment'ına kadar tenant'larını kaybeder.

Bir uygulama ortak sunucudan ayrıldığında veya projesi silindiğinde, veritabanı ve kullanıcısı verisiyle birlikte sunucuda kalır. `GET /api/databases/{id}/tenants` bir sunucunun tenant'larını ve her birine bağlanan uygulamaları listeler. `DELETE /api/databases/{id}/tenants/{tenant}` hiçbir uygulamanın kullanmadığı bir tenant'ı kullanıcısı, veritabanı ve verisiyle birlikte siler.

### Veritabanı Bağlantı Bilgileri ve Parolalar

Admin yetkisi olan bir hesap bir veritabanının parolalarını her zaman okuyabilir: `GET /api/databases/{id}/credentials` root hesabını ve her tenant'ı kullanıcısı, parolası, veritabanı ve r3v3rs3 sunucusunun `127.0.0.1` adresindeki bağlantı dizesiyle döndürür. Her okuma audit log'a parolasız bir `get_database_credentials` kaydı yazar.

`POST /api/databases/{id}/password` bir hesaba yeni parola verir: `{"tenant": null}` gövdesi root parolasını, `{"tenant": "<ad>"}` gövdesi bir tenant'ın parolasını değiştirir. Komut veritabanı container'ının içinde çalışır, yeni parola platform anahtarıyla mühürlenir ve hesapla bağlanan her uygulama yeni parolayla yeni bir deployment başlatır. Yanıt hesabı yeni parolasıyla döndürür ve deployment'ı başlayan (`redeployed`) ile başlamayan (`failed`) uygulamaları listeler. Ortak bir sunucunun uygulamaları kendi tenant'larıyla bağlanır, bu yüzden orada yeni bir root parolası hiçbir uygulamayı yeniden deploy etmez. Redis'te yeni root parolası hemen geçerli olur. ACL dosyası parolayı yeniden başlatmalarda ve deployment'larda korur. Parolasız oluşturulmuş bir Redis ilk parolasını bu yolla alır. Veritabanı yeni root parolasını reddederse saklanan parola eskisi olarak kalır.

**Veritabanları** sayfasında ortak bir sunucu **Ortak** etiketini taşır ve uygulama formu onu `<ad> (ortak)` olarak listeler. Admin hesabı için bir satırın göz butonu **Bağlantı bilgileri** panelini açar: root hesabı ve her tenant kullanıcısı, parolası, bağlantı dizesi ve onu kullanan uygulamalarla listelenir. **Bağlantı** sütunu sunucunun kendisindeki bir istemci için `127.0.0.1` üzerindeki host port'u gösterir. **İç bağlantı** sütunu ortak network'teki bir uygulama veya container için `r3v3rs3-<veritabanı id>` adresini ve container port'unu gösterir. **Parolayı yenile** (teal yenile) bir satırın parolasını değiştirir. **Tenant'ı sil** (kırmızı çöp) hiçbir uygulamanın kullanmadığı bir tenant'ta görünür.

Bir veritabanının deployment'ı blue-green değildir, çünkü sabit port eski container durmadan boşalmaz: r3v3rs3 eski container'ı durdurur, yenisini başlatır ve sağlık kontrolünü bekler; veritabanı birkaç saniye sonra yanıtlamaya devam eder.

### Veritabanı Konsolu Gezinimi ve Yedekler Sekmesi

Yönetilen bir veritabanının detayları açıldığında (`/apps/{id}`), veritabanı motorlarına özel bir konsol görüntülenir:
- **Özel Yedekler Sekmesi**: Standart uygulama **Dağıtımlar** sekmesinin yerini doğrudan **Yedekler** sekmesi (`/databases/{id}/backups`) alır; tek tıkla anlık snapshot yedekleme, belirli bir ana dönme (PITR), yedek tatbikatı doğrulama ve WAL segment arşivleme imkânı sunar.
- **Veritabanı Motor Özeti**: Genel bakış paneli Git dağıtım geçmişi yerine veritabanı motor türünü, container ve host portlarını, hedef düğümü ve doğrudan yedek durumunu gösterir.
- **Entegre Gezinim**: Üst sekme çubuğundaki **Geri** butonu doğrudan **Veritabanları** (`/databases`) merkezine yönlendirir.

### Bir uygulamayı bağlamak

App formundaki **Veritabanı** alanı, bir uygulamayı bu sunucudaki bir veritabanına bağlar. Uygulamanın sonraki deployment'ı bağlantıyı container'ının ortamına ekler: kullanıcıyı, üretilmiş parolayı ve portu taşıyan `DATABASE_URL`, artı motorun değişkenleri; örneğin PostgreSQL için `POSTGRES_HOST`, `POSTGRES_PORT`, `POSTGRES_USER`, `POSTGRES_PASSWORD` ve `POSTGRES_DATABASE`, MariaDB ve MySQL için `MYSQL_*`, MongoDB için `MONGO_*`, Redis için `REDIS_URL`. Uygulama ve veritabanı ortak `r3v3rs3-shared` Docker network'ündedir. Bu yüzden uygulama veritabanına `r3v3rs3-<veritabanı id>` host adıyla, motorun container port'undan ulaşır; örneğin PostgreSQL için `5432`. Veritabanının `127.0.0.1` üzerinde yayınladığı port yalnız r3v3rs3'e ve hostun kendisine hizmet eder; hiçbir container ona ulaşamaz. Uygulama ve veritabanı aynı target'ta çalışmalıdır, aksi hâlde deployment nedeniyle başarısız olur.

Compose uygulaması da aynı değişkenleri alır. Compose dosyası bunları kullanabilir, örneğin `${DATABASE_URL}`. r3v3rs3 değişkenleri ana trafik servisine (uygulamanın `service` alanı) kendisi verir. Bu servis `r3v3rs3-shared` network'üne de katılır ve Compose projesinin varsayılan network'ünde kalır. Dosyadaki başka bir servis, örneğin bir worker, veritabanına yalnız Compose dosyası o servisi bu network'e koyarsa (serviste `networks: [default, r3v3rs3-shared]`, üst düzey `networks` altında `external: true` ile `r3v3rs3-shared`) ve değişkenleri ona verirse ulaşır. `network_mode` kullanan bir ana trafik servisi bir network'e katılamaz. Bu yüzden deployment'ı başarısız olur ve bu nedeni yazar.

Yerel target'taki bir MongoDB veritabanı `rs0` adlı tek üyeli bir replica set olarak çalışır; çünkü oplog'u yalnız bir replica set yazar. Deployment, replica set'i ilk açılışta başlatır. Önceden çalışan bir MongoDB, sonraki deployment'ında verisini korur. r3v3rs3'ün verdiği her MongoDB bağlantı adresi `directConnection=true` ile biter: replica set, üyesini ortak network'teki host adıyla adlandırır. Bu ağın dışındaki bir istemci o adı çözemez; bu yüzden sürücünün adresteki host'ta kalması gerekir.

Projesi olmayan bir veritabanında, yani paylaşılan bir sunucuda, her proje ortamı ve projesi olmayan her uygulama kendi kullanıcısı ve veritabanıyla bağlanır; r3v3rs3 bunları ilk deployment'ta oluşturur. Veritabanıyla aynı proje ortamındaki bir uygulama root kullanıcısıyla bağlanır. Veritabanı çalışmadığı sürece bağlı bir uygulamanın deployment'ı nedeniyle başarısız olur ve eski container karşılamaya devam eder. Bir uygulamanın kullandığı veritabanı silinemez: silme, uygulamalar bağlantılarını kesene kadar `409 database_in_use` yanıtını alır ve veritabanları sayfası her veritabanını kullanan uygulamaları gösterir.

Veritabanı local target ister ve sayfayı yalnız Edit izni olan bir hesap görür. Her oluşturma ve silme audit log'una geçer.

### Veritabanı Klonlama ve Branching

Veritabanı satırındaki **Klonla** butonu, mevcut bir veritabanının bağımsız yeni bir kopyasını (branch) oluşturur:

- **Adlandırma ve Kurulum**: Yeni veritabanı adını (varsayılan `{name}-clone`) ve isteğe bağlı host portunu sorarak r3v3rs3, kendi özel volume'ü (`{name}-data`), benzersiz yeni parolası ve `127.0.0.1` üzerinde ayrılan portuyla yeni bir veritabanı uygulaması oluşturur.
- **Canlı Dump veya Yedekten Geri Yükleme**: Kaynak veritabanı çalışıyorsa r3v3rs3 doğrudan çalışan container'dan `exec` ile anlık canlı dump alır. Kaynak veritabanı durdurulmuşsa otomatik olarak en son doğrulanmış yedek dump'ını kullanır.
- **Otomatik Geri Yükleme**: Klonun deployment'ı, klon hizmete girmeden önce dump'ı geri yükler. Bu yüzden deployment yalnız veri eksiksiz olduğunda `running` olur. Geri yükleme başarısız olursa deployment `failed` olur ve mesajında sebebi yazar. Veritabanı listede kalır ve volume'ünde verinin bir kısmı bulunabilir. Sebebi okuyun, veritabanını silin ve yeni bir klon başlatın. Klon, kaynağın tenant kayıtlarını aynı parolalarla alır; kopyalanan tenant veritabanları aynı kimlik bilgilerini kabul eder.
- **İzole Test ve Staging**: Klonlanan veritabanı tamamen bağımsız bir volume, port ve kimlik bilgilerine sahip olduğundan geliştiricilerin canlı veriyi etkilemeden migrasyonları test etmesine, staging ortamı kurmasına veya hata ayıklamasına olanak tanır.

### Veritabanı Read Replica & Okuma Yük Dengeleme

Yüksek okuma trafiği ve okuma/yazma ayrımı (read/write splitting) için her veritabanı satırında **Replica Oluştur** işlemi bulunur:

- **Tek Tıkla Kurulum**: Yeni replica adını (varsayılan `{name}-replica`) soran r3v3rs3, birincil (Primary) veritabanına bağlı (`replica_of`) yeni bir kopya veritabanı oluşturur. Birincil veritabanının kimlik doğrulama parolasını otomatik olarak kopyaya eşitler ve replica container'ını ayağa kaldırır.
- **Ayrılmış Okuma Uç Noktası**: Her replica kendi bağımsız host portu ve volume'ü üzerinde çalışarak raporlama ve yoğun okuma sorgularının yazma trafiğini yavaşlatmasını önler.
- **Otomatik Çoklu Replica Ortam Değişkeni Enjeksiyonu**: Bir uygulama, aktif read replica'ları bulunan bir birincil veritabanına bağlandığında, r3v3rs3 container ortamına şu değişkenleri otomatik olarak ekler:
  - `DATABASE_URL`: Yazma işlemleri için birincil veritabanı bağlantı adresi.
  - `DATABASE_READ_URL` ve `DATABASE_REPLICA_URL`: Aktif read replica'yı hedefleyen bağlantı adresi.
  - `DATABASE_READ_URLS`: Aktif tüm replica bağlantı adreslerinin virgülle ayrılmış listesi; çoklu sunucu destekleyen bağlantı havuzlarının (JDBC, Prisma, pgpool, typeorm vb.) okuma trafiğini tüm replikalar arasında dağıtmasını sağlar.
  - Motora özel read değişkenleri (ör. `POSTGRES_READ_HOST`, `POSTGRES_READ_PORT`, `MYSQL_READ_HOST` vb.).

### Veritabanı Web Yönetim Arayüzleri

Görsel veri inceleme, sorgulama ve şema yönetimi için r3v3rs3, **App Store** bünyesinde resmi tek tıkla kurulabilir veritabanı yönetim arayüzleri sunar:
- **pgAdmin 4**: PostgreSQL için zengin özellikli yönetim ve SQL geliştirme platformu.
- **phpMyAdmin**: MySQL ve MariaDB veritabanları için web yönetim arayüzü.
- **Redis Commander**: Redis örnekleri için hızlı web tabanlı anahtar-değer yönetim aracı.
- **Adminer**: Tek container'da çoklu motor destekleyen (PostgreSQL, MySQL, SQLite, MongoDB) hafif veritabanı yöneticisi.
- **Mongo Express**: MongoDB için etkileşimli döküman ve koleksiyon yönetim paneli.

**Veritabanları** sayfasında her veritabanı satırı, ilgili veritabanı motoruna uygun App Store şablonunu doğrudan açan bir **Web Arayüzü** kısayol bağlantısı içerir. Böyle bir arayüz, her uygulama gibi ortak network'tedir ve target'ındaki her veritabanı sunucusuna ulaşır. Arayüze `r3v3rs3-<veritabanı id>` host adını ve motorun container port'unu verin, örneğin phpMyAdmin için `PMA_HOST=r3v3rs3-<veritabanı id>`. Sonra **Bağlantı bilgileri** panelindeki root hesabıyla giriş yapın. Arayüz uygulamasının **Veritabanı** alanını boş bırakın: bu alan uygulamaya root hesabını değil, bir tenant hesabını verir.

### Yedekler

Veritabanı satırındaki **Yedekler** eylem butonu o veritabanının yedeklerini açar. **Şimdi yedekle**, engine'in dump'ını container'ın içinde çalıştırır (PostgreSQL için `pg_dumpall`, bütün kullanıcı şemaları için `mariadb-dump` veya `mysqldump`, `mongodump`; Redis `SAVE` çalıştırır ve dump dosyasını alır), gzip'ler ve config dizinindeki `backups` dizinine kaydeder; veritabanı başına bir klasör, dosyanın SHA-256'sını taşıyan bir JSON manifest ile birlikte. Yedek, sunucunun bütün tenant veritabanlarını içerir ama parola içermez: dump, rol parolalarını, MySQL hesap şemasını (ve GTID kümesini) ve MongoDB `admin` veritabanını dışarıda bırakır. Geri yüklemeden sonra r3v3rs3 her tenant'ın kayıtlı parolasını yeniden atar; tenant'lar eskisi gibi oturum açar. Başarısız bir geri yükleme son denemesinin hatasını bildirir. Agent target üzerindeki bir veritabanı yedek alamaz; çünkü dump container'ın içinde çalışır.

Bir veritabanının yedek klasörü uygulamanın id'sini taşır (`backups/<id>`). Volume yedeklerinin klasörü de aynı id'yi taşır (`backups/volumes/<id>`). Bu yüzden uygulamanın adını değiştirdiğinizde yedekleri korunur ve eski adla oluşturulan yeni bir uygulama bu yedekleri almaz. Eski sürümler klasörlere uygulamanın adını veriyordu. Güncellemeden sonraki ilk açılışta bu klasörlerin adı değiştirilir ve eski adla bir link bırakılır. r3v3rs3 bu linki güncellemeden sonra kullanmaz, isterseniz silebilirsiniz.

Bir uygulama silindiğinde yedekleri korunur: iki klasörün adı da `<id>.deleted-<unix ms>` olarak değiştirilir. Yedeklere artık ihtiyacınız yoksa adı değiştirilen klasörü elle silin.

Merkezi yedekleme ayarları (**Yedekler** konsolunda veya doğrudan depolama bağlantısıyla yönetilir), her veritabanının yedeklendiği UTC'deki günlük saati, veritabanı başına kalacak yedek sayısını (en eskiler önce gider), uzak depolama hedeflerini ve nabız (heartbeat) izleme kontrolünü yapılandırır:

- **Zamanlama ve saklama**: Saat `HH:MM` biçimindedir ve `00:00` ile `23:59` arasındadır. Boş değer zamanlamayı kapatır. Kalacak yedek sayısı 1 veya daha fazladır. Sunucu başka her değeri `400 invalid_backup_config` ile reddeder ve kayıtlı ayarları korur.
- **S3**: Bucket'ı yolunda taşıyan bir `http` veya `https` endpoint, bir region, bir key prefix, bir access key ve secret key.
- **SFTP**: `host`, `port` (varsayılan 22), `user`, hedef `path`, sunucunun zorunlu `host_key` değeri ve isteğe bağlı SSH private key (veya parola) ile aktarım.
- **rsync**: SSH üzerinden uzak hedef dizine `rsync` ile yedek aktarımı. SSH kullanan hedef için de sunucunun `host_key` değeri gerekir. `rsync://` hedefinin ve yerel dizinin host key'i yoktur. `rsync://` yedekleri şifrelemeden gönderir.
- **SSH host key** (`host_key`): r3v3rs3 yedeği yalnız bu anahtara sahip sunucuya gönderir. Anahtarı `ssh-keyscan -t ed25519 backup.example.com` ile okuyun (başka bir port için `-p <port>` ekleyin). Yedek sunucusundaki `/etc/ssh/ssh_host_ed25519_key.pub` dosyasıyla karşılaştırın. Anahtar türünü ve anahtarı içeren satırı yapıştırın. Anahtar yoksa r3v3rs3 yedeği göndermez ve sebebini sunucu log'una yazar. Sunucunun anahtarı değişirse bu değeri güncelleyin. rsync hedefinin SSH seçenekleri `StrictHostKeyChecking`, `UserKnownHostsFile` ve `-F` içeremez.
- **Dead Man's Snitch / Heartbeat İzleme**: İsteğe bağlı bir sinyal (ping) URL'si (örn. Healthchecks.io, Dead Man's Snitch veya Better Stack). Günlük planlı yedekler başarıyla tamamlandığında r3v3rs3 bu adrese `r3v3rs3-heartbeat` User-Agent başlığıyla bir HTTP GET çağrısı yapar. Herhangi bir planlı yedekleme başarısız olursa bu ping atlanarak yerine `backup.failure` giden webhook bildirimi gönderilir; böylece harici servisler sessiz yedekleme arızalarını anında fark eder. Bu URL'nin yolu veya sorgu kısmı çoğunlukla izleme servisinin token'ıdır. Bu yüzden panel, API, MCP ve CLI yalnız şemayı, host'u ve portu gösterir, örneğin `https://hc-ping.com/[REDACTED]`. Ayarları gösterilen değerle kaydederseniz kayıtlı URL korunur. URL'yi değiştirmek için URL'nin tamamını yeniden girin. URL'yi kaldırmak için alanı boş bırakın.

Uzak yedekler de uygulamanın id'sini taşır. Bu yüzden adı değişen bir veritabanının uzak yedekleri korunur ve eski adla oluşturulan yeni bir veritabanı bu yedekleri almaz:

- **S3**: Veritabanı yedeği `<prefix>/<id>/<ad>/<yedek id>.dump.gz`, volume snapshot'ı `<prefix>/volumes/<id>/<ad>/<volume>/<yedek id>.tar.gz` key'iyle saklanır.
- **SFTP** ve **rsync**: Yedekler hedef yolun altındaki `<id>` klasöründe saklanır. Her dump'ın yanındaki JSON manifest veritabanının adını içerir.

Eski sürümler uzak yedeklere uygulamanın adını veriyordu. r3v3rs3 bu yedekleri taşımaz. Filtresiz S3 listesi bunları key'lerindeki adla gösterir. Bu yedekler indirilebilir ve geri yüklenebilir.

S3 endpoint'i ve heartbeat URL'si private ve loopback adresler dahil herhangi bir adresi gösterebilir. Böylece yerel ağdaki bir MinIO sunucusu veya izleme servisi de çalışır. r3v3rs3 bu istekleri sunucudan gönderir ve S3 indirmesi yanıtın gövdesini döndürür. Bu yüzden yedek ayarlarını değiştirebilen bir hesap (admin hesabı veya proxy listesi olmayan editör) sunucunun kendi ağındaki adreslere istek göndermesini sağlayabilir. Bu, böyle bir hesabın zaten sahip olduğu erişimin ötesine geçmez, çünkü bu hesap sunucuda herhangi bir Compose dosyasını çalıştırabilir.

Her yeni yedek yapılandırılan uzak hedeflere aktarılır; başarısız bir yükleme yalnız sunucu log'una geçer, çünkü yerel kopya vardır. Uzak kimlik bilgileri `r3v3rs3.key` ile şifrelenir.

Yedeklerin boyut sınırı yoktur. Yedek alma, geri yükleme ve indirme işlemleri veriyi diskteki dosyalar üzerinden sınırlı parçalar hâlinde taşır. Bu yüzden sunucunun belleği veritabanının boyutuyla birlikte büyümez. Diskte 1 GiB'tan az boş alan kalacaksa sıkıştırılmış dosyanın açılması ve S3 indirmesi durur. Yarım kalan dosya silinir. S3'teki bir yedek dışarıdan gelen veridir. Açıldığında diske sığmayacak kadar büyüyen küçük bir arşiv de aynı noktada durur ve diski doldurmaz. 16 MiB'tan büyük bir yedek S3'e 16 MiB'lık parçalar hâlinde multipart upload ile gönderilir. Bir parça başarısız olursa yükleme iptal edilir. Bu yüzden bucket'ta yarım nesne kalmaz. r3v3rs3'ün bir container içinde çalıştırdığı dump, geri yükleme ve diğer komutlar altı saat sonra sonlandırılır. Bu yüzden takılan bir komut veritabanını süresiz olarak meşgul etmez.

Platform ayarları kaydedilince veya sunucu durdurulunca r3v3rs3 süren yedeği ve temel yedeği durdurur. Container içindeki komut sonlandırılır ve yarım kalan dosyalar silinir. Elle başlattığınız yedek hata döner, bu yüzden onu yeniden başlatın. Zamanlanmış yedek, platform açıldıktan sonra yeniden alınır. Dump tamamlanmışsa yerel yedek kalır, uzak hedefe yükleme durur ve bu durum sunucu log'una yazılır. r3v3rs3 kendi durdurduğu yedek için hata bildirimi göndermez. Süren geri yükleme durdurulmaz, çünkü yarım kalan geri yükleme veritabanını bozar.

#### Geri Yükleme & Periyodik Doğrulama Testi

**Geri yükle**, kayıtlı dump'ı çalışan container'a yazar ve engine'in restore komutunu çalıştırır (`psql`, `mariadb`, `mysql`, `mongorestore --drop`). Redis dump dosyasını data volume'üne alır ve yeniden başlar; bu yüzden restore, sunucu geri geldikten sonra tamamlanır. AOF yazan bir Redis'te AOF, yeniden başlatma süresince kenara alınır. Ardından geri yüklenen veriden yeniden yazılır. Arşiv de yeni bir temel yedek ile yeni bir zaman çizgisine başlar. Geri yükleme veritabanının verisinin yerine geçer.

Yedekler, arşivlenen log dosyaları ve dump'lar boyutları ne olursa olsun sunucu ile container arasında parça parça taşınır. Bir dosya container'a geçici bir adla ulaşır ve eski dosyanın yerine tek bir yeniden adlandırma ile geçer.

Yedeklerin bozulmadan saklandığını ve geri yüklenebilir olduğunu garanti etmek için r3v3rs3 otomatik periyodik geri yükleme doğrulama testi ve kurtarma simülasyonu içerir. Sistem gzipped dump'ların hatasız açıldığını, veritabanı format imzalarını ve simülasyon bütünlüğünü doğrular:

- **Şema ve Veri Simülasyonu (Restore Drill)**: Canlı veritabanını kirletmeden ve ek container ayağa kaldırmadan dump'ı akış hâlinde açar ve okurken ayrıştırır. Bu yüzden her boyuttaki dump belleğe alınmadan doğrulanır:
  - **SQL Dump'ları (PostgreSQL / MySQL / MariaDB)**: `CREATE TABLE` tanımlarını inceler, tablo adlarını çıkarır, veri yüklerini (`COPY ... FROM stdin` veya `INSERT INTO`) tespit eder ve dump aracının en son yazdığı bitiş satırını arar: `pg_dumpall` dump'ında `-- PostgreSQL database cluster dump complete`, `pg_dump` dump'ında `-- PostgreSQL database dump complete`, MySQL veya MariaDB dump'ında `-- Dump completed on ...`. Başarısız bir çalıştırmanın yarıda kestiği dump'ta bu satır yoktur ve kontrol başarısız olur. Kullanıcı verisi olmayan bir sunucunun eksiksiz dump'ı kontrolden geçer.
  - **Redis RDB**: İkili `REDIS` sihirli baytlarını, dosya sonundaki EOF opcode'unu ve CRC-64 sağlama toplamını doğrular.
  - **MongoDB arşivi**: Arşivin sihirli baytlarını ve `mongodump --archive` komutunun son koleksiyondan sonra yazdığı bitiş baytlarını doğrular.
  - **SQLite 3**: Standart SQLite başlığını, sayfa boyutlarını ve sürüm numaralarını teyit eder.
- **Tanılama Metrikleri ve Tablo Örnekleri**: Doğrulanan her yedek ayrıntılı metrikler kaydeder: simülasyon süresi (`drill_duration_ms`), tespit edilen tablo sayısı, örnek tablo listesi, şema nesnesi sayısı ve gerçek veri satırlarının varlığı (`has_data`).
- **Etkileşimli Simülasyon Rapor Modalı**: WebUI'da onay rozetine (`✓ Doğrulandı (N tablo)`) tıklandığında durum banner'ı, format ve süre metrikleri, tablo sayısı ve çıkarılan tablo etiketlerini içeren ayrıntılı bir tanılama modalı açılır. Yöneticiler **Kurtarma Simülasyonu Çalıştır** butonuyla veya `POST /api/databases/{id}/backups/{name}/verify` ile testi anında yeniden başlatabilir.
- **Acil Doğrulama Hatası Bildirimleri**: Bir yedek sağlama toplamı, gzip açma veya şema simülasyonu aşamasında başarısız olursa r3v3rs3 harici izleme sistemlerini felaket anından önce haberdar etmek için anında `backup.verification_failed` webhook olayını (`BackupVerificationFailed`) tetikler.

#### Zaman Noktasına Geri Dönüş (PITR) ve Sürekli Günlük Arşivleme

Gecelik veya periyodik tam dump'ların ötesinde r3v3rs3, yerel her yönetilen veritabanını kurtarma penceresi içindeki herhangi bir saniyeye geri döndürür. Her motor kendi değişiklik günlüğünü yazar. Platform, bu günlüğün yeni kısmını dakikada bir `<config-dir>/backups/<db_id>/wal/` dizinine kopyalar:

- **PostgreSQL**: Sunucu, kapanan WAL dosyalarını arşivler (`archive_mode`, 60 saniyelik `archive_timeout`). Temel yedek bir `pg_basebackup` çıktısıdır. Kurtarma, WAL'ı `recovery_target_time` ile yeniden uygular.
- **MySQL / MariaDB**: Sunucu satır tabanlı bir binary log yazar. Temel yedek, binary log koordinatlarını taşıyan bir dump'tır. Kurtarma, günlüğü `mysqlbinlog` veya `mariadb-binlog --stop-datetime` ile yeniden uygular.
- **MongoDB**: Veritabanı tek üyeli bir replica set (`rs0`) olarak çalışır, çünkü oplog'u yalnız bir replica set yazar. Temel yedek bir `mongodump --oplog` arşividir. Kurtarma, arşivlenmiş oplog'u `mongorestore --oplogLimit` ile yeniden uygular. Bağlantı adresleri `directConnection=true` taşır.
- **Redis**: Sunucu, zaman damgalı bir append-only dosyası (AOF) tutar. Temel yedek AOF'u yeniden yazar. Kurtarma, arşivlenmiş AOF'u `redis-check-aof --truncate-to-timestamp` ile hedefte keser. Sunucu temel yedeği kopyalarken durursa sonraki arşivleme, o yedeği AOF'u yeniden yazmadan tamamlar. Böylece arşivde boşluk oluşmaz.

Yeniden uygulama, hedefin saniyesinden önce durur. Platformun hesap kayıtları hiçbir yeniden uygulamaya girmez. Bu yüzden bir kurtarma, silinmiş bir kullanıcıyı veya eski bir parolayı geri getirmez. Arşivlemeden önce çalışan bir veritabanı verisini korur ve bir sonraki deployment'ında arşivlemeye başlar. Agent hedefindeki bir veritabanı günlüğünü arşivlemez.

- **Kurtarma Penceresi (Recovery Window)**: Yedekler sayfasında en eski temel (base) yedekten en son kaydedilen değişiklik günlüğü segmentine kadar olan etkin zaman aralığı, toplam temel yedek ve arşivlenmiş WAL sayısı net bir özetle gösterilir.
- **Arşivlenmiş WAL Segmentleri İnceleme Modal'ı**: Operatörler kurtarma penceresi banner'ındaki **WAL Segmentleri** butonuna veya satır içi WAL sayaç etiketine tıklayarak interaktif segment denetleme modal'ını açabilir (`GET /api/databases/{id}/wal/segments`). Denetleyici, özet KPI metrikleri (toplam segment adedi, birikmiş saklama boyutu ve log zaman aralığı) ile dosya adı, sıkıştırılmış boyut, sıra başlama/bitiş aralığı, SHA-256 bütünlük sağlaması ve arşivlenme zamanını listeleyen bir tablo ve isteğe bağlı **Güncel Segmenti Arşivle** aksiyonu sunar.
- **Hemen Arşivleme**: **Şimdi WAL Arşivle** (`POST /api/databases/{id}/wal/archive`), değişiklik günlüğünü o ana kadar hemen kopyalar. Böylece kurtarma penceresi şimdiye ulaşır. İlk çağrı, ilk temel yedeği alır.
- **İlk Temel Yedek**: r3v3rs3 her veritabanının değişiklik günlüğünü dakikada bir kopyalar ve bir veritabanının ilk temel yedeğini kendiliğinden alır. Bu temel yedek başarısız olursa sunucu log'u hatayı yazar ve sonraki deneme bekler: ilk hatadan sonra 5 dakika, sonra her seferinde iki katı, en fazla 6 saat. Bir veritabanındaki hata, diğer veritabanlarının değişiklik günlüğünün kopyalanmasını durdurmaz.
- **Saniye Hassasiyetinde Geri Dönüş**: **PITR Geri Yükle** işlemi hedeflenen kesin zaman damgasını sorar (RFC3339 biçimi, örn. `2026-10-21T04:30:00Z` veya unix milisaniyesi). r3v3rs3 otomatik olarak:
  1. Çalışan veritabanının en yeni değişiklik günlüğünü arşivler.
  2. Hedefi içeren zaman çizgisinde, hedeften önce biten en yeni temel yedeği seçer.
  3. O temel yedekten sonraki arşivlenmiş günlüğü hedeften önceki saniyeye kadar yeniden uygular.
- **Zaman Çizgileri**: Yerinde bir kurtarmadan sonra veritabanı yeni bir geçmiş yazar. Kurtarmadan önceki arşiv, kurtarmadan önceki hedefler için erişilebilir kalır. Kurtarma hemen yeni bir temel yedek alır. Böylece kurtarmadan sonraki yazmalar da kurtarılabilir. Bir motorun günlüğü, arşivin henüz kopyalamadığı kayıtları kaybederse (dolup başa dönen bir MongoDB oplog'u veya elle yeniden yazılan bir Redis AOF'u), yeni bir zaman çizgisi başlar ve boşluğun içindeki bir hedef reddedilir.
- **Hatalar**: Arşivlenmiş bir dosyası eksik olan kurtarma, o dosyanın adını verir ve veritabanını olduğu gibi bırakır. Yarıda başarısız olan bir yeniden uygulama, eski veriyi geri koyar ve veritabanını onunla başlatır.
- **Güvenli Dal Oluşturma (PITR Clone)**: İsteğe bağlı olarak yeni bir dal (branch) adı girilirse, r3v3rs3 mevcut canlı veritabanını bozmadan tamamen ayrı bir host portu, data volume'ü ve yetkileriyle yeni bir veritabanı kurar. Böylece geliştiriciler canlı ortamı kesintiye uğratmadan geçmiş veriyi inceleyebilir veya silinen tabloları kurtarabilir. Dal kendi `{name}-data` volume'ünü ve kaynağın tenant kayıtlarını aynı parolalarla alır. Dal adı boş bırakıldığında onay ile mevcut veritabanı üzerinde geri yükleme yapılır.
- **Saklama**: Yedek saklama ayarı, bütün zaman çizgileri boyunca o sayıda temel yedek tutar. Yalnız silinen temel yedeklerin ihtiyaç duyduğu arşivlenmiş günlük de onlarla birlikte silinir.

#### Uzak S3 Yedek Gezgini & Felaket Kurtarma (Disaster Recovery)

Yerel depolama alanı kaybolduğunda, diskler arızalandığında veya sunucu sıfırdan kurulduğunda r3v3rs3; AWS S3, Cloudflare R2 veya MinIO uzak deposundaki snapshot'ları doğrudan keşfetme, indirme ve geri yükleme imkanı sunar:

- **S3 Snapshot Gezgini**: WebUI üzerindeki **S3 / Uzak Yedekler** paneli veya `GET /api/databases/s3/backups` uç noktasıyla uzak bucket'ta arşivlenen tüm veritabanı yedeklerini canlı olarak listeleyin. Gezgin; kaynak veritabanı adı, yedek kimliği, dosya boyutu ve zaman damgası bilgileriyle anlık arama/filtreleme sağlar. `?database=<ad>`, yalnızca bu adı şu an taşıyan veritabanının id'siyle saklanan yedekleri listeler. Bu adda bir veritabanı yoksa liste, key'inde bu ad geçen yedekleri gösterir. XML entity'leri içeren nesne anahtarları (örneğin `&amp;` veya `&lt;`) otomatik olarak çözülür.
- **Doğrudan Snapshot İndirme**: Uzak depodaki herhangi bir veritabanı dump arşivini `GET /api/databases/s3/download?key={key}` ile doğrudan yerel bilgisayarınıza indirin. İndirme ve geri yükleme, listede görünen key'in tamamını ister. Ayarlanan prefix'in dışındaki bir key `404 backup_not_found` yanıtını alır.
- **Mevcut Veritabanına S3'ten Geri Yükleme**: Çalışan bir veritabanını tek tıkla S3'teki herhangi bir geçmiş snapshot'a döndürün (`POST /api/databases/s3/restore` ve `target_db_id`).
- **Felaket Kurtarma Sihirbazı (Disaster Recovery)**: Sunucu tamamen çöktüğünde veya sıfırdan yeni bir sunucu kurulduğunda, S3 snapshot'ından tek tıkla yepyeni ve çalışan bir veritabanı ayağa kaldırın (`POST /api/databases/s3/restore`, `new_database_name` ve `engine`). r3v3rs3 snapshot'ı indirip açar, veritabanını kendi volume'üyle oluşturur ve deployment'ını başlatır. Bu deployment, veritabanı hizmete girmeden önce snapshot'ı geri yükler. Klonda olduğu gibi, geri yükleme başarısız olursa deployment `failed` olur ve sebebi yazar. Veritabanı siz silene kadar listede kalır.

## Deployment'lar

`POST /api/apps/{id}/deploy` bir deployment başlatır ve onu `queued` durumuyla döndürür. `GET /api/deployments/{id}` ilerlemeyi gösterir.

1. r3v3rs3 image'ı çeker ve özetini kaydeder. Git kaynağında branch'i clone eder, commit'i kaydeder, image'ı `r3v3rs3/<app id>:<deployment id>` adıyla build eder ve image id'sini kaydeder. Compose kaynağında branch'i clone eder, commit'i kaydeder, `docker compose up --build` çalıştırır ve 3. adımla devam eder.
2. `r3v3rs3-<app id>-<deployment id>` container'ını target'ın ortak `r3v3rs3-shared` network'ünde, `r3v3rs3-<app id>` host adıyla oluşturur. Target'taki her image uygulaması, Git uygulaması ve veritabanı bu network'tedir, tıpkı Coolify ve Dokploy'un ortak network'ü gibi. Bu yüzden bir target'ın uygulamaları birbirine ve her veritabanına host adıyla ulaşır. Bir Compose uygulaması kendi projesinin network'ünde kalır. Container portunu `127.0.0.1` üzerindeki boş bir porttan dışarı açar. Böylece network'ün dışından container'a yalnız host üzerindeki r3v3rs3 ulaşır.
3. Sağlık kontrolü için en fazla 120 saniye bekler. Duran veya kontrolden geçemeyen bir container deployment'ı `failed` ile bitirir. Hata mesajı container log'unun son satırlarını içerir. Eski container istekleri karşılamaya devam eder.
4. Deployment'ı `running`, öncekini `superseded` olarak işaretler ve alan adlarını yeni container'a yönlendirir.
5. 10 saniye sonra eski container'ı durdurur ve siler. Bu süre, eski container'daki açık isteklerin bitmesi içindir.

Bir uygulama aynı anda tek bir deployment çalıştırır. Bir deployment sürerken gelen ikinci deploy, geri alma veya silme isteği `409 app_busy` alır. Bir deployment, durumu `running` olur olmaz istekleri karşılar. İşi ise eski container'ın drain süresi bitip container silinene kadar sürer. Deployment `finished_at` zamanını ancak o anda alır, uygulama da o ana kadar meşgul kalır. Bir deployment sürerken gelen [webhook](#webhook-lar) push'u ise bir deployment daha kuyruğa alır. Sunucu yeniden başlarsa bitmemiş deployment `the server stopped during the deployment` mesajıyla `failed` olur ve `deployment_failed` bildirimi gönderilir. Aktif veya bekleyen bir deployment'ı `POST /api/deployments/{id}/cancel` ile (veya CLI üzerinden `r3 app cancel-deployment <id>` ile) iptal edebilirsiniz. İptal, işi durdurur ve yeni container'ı siler. Deployment eski container'ları durdurduysa onları yeniden başlatır. Uygulama, bu işlemler bitene kadar meşgul kalır. Agent hedefinde çalışmaya başlamış bir `docker compose up` komutunun önce bitmesi beklenir.

| Durum              | Anlamı                                                                                         |
|--------------------|------------------------------------------------------------------------------------------------|
| `pending_approval` | Dağıtım manuel onay veya bakım penceresi bekliyor.                                             |
| `queued`           | Deployment başlamayı bekliyor.                                                                 |
| `building`         | r3v3rs3 branch'i clone ediyor ve image'ı build ediyor veya Compose dosyasını okuyor.           |
| `deploying`        | Image çekiliyor, `docker compose up` çalışıyor veya yeni container sağlık kontrolünü bekliyor. |
| `running`          | Deployment'ın container'ı uygulamayı sunuyor.                                                  |
| `superseded`       | Daha yeni bir deployment bunun yerini aldı.                                                    |
| `failed`           | Deployment durdu. Nedeni `message` alanındadır.                                                |
| `cancelled`        | Dağıtım reddedildi veya iptal edildi. Nedeni `message` alanındadır.                            |

### Durdurma, başlatma ve yeniden başlatma

`POST /api/apps/{id}/stop`, uygulamanın çalışan deployment'ına ait container'ları durdurur ve silmez. Compose uygulamasında `docker compose stop` çalışır. Durdurulmuş uygulamanın alan adları, hata sayfası temasının sayfasıyla `503` döndürür. Uygulama listesi ve uygulama sayfası uygulamayı "durduruldu" olarak gösterir. Docker veya sunucu yeniden başlasa da durdurulmuş container kapalı kalır. Platform temizliği de bu container'ı silmez.

`POST /api/apps/{id}/start`, aynı container'ları build, pull veya yeni container olmadan yeniden başlatır (Compose uygulamasında `docker compose start`). Ardından alan adları yeniden bu container'lara yönlenir. `POST /api/apps/{id}/restart`, container'ları durdurup yeniden başlatır. Durdurulmuş bir uygulamada yalnızca başlatır. Çalışan deployment'ı olmayan uygulama `409 app_not_deployed` döndürür. Üç işlem de Edit izni ister ve denetim kaydına `stop_app`, `start_app` ve `restart_app` eylemlerini yazar. Aynı adlı MCP araçları ve `r3 app stop|start|restart <id>` komutları bu işlemleri yapar. Uygulama sayfasında bu işlemler **Durdur**, **Başlat** ve **Yeniden Başlat** butonlarıdır.

Uygulama durdurulmuşken r3v3rs3 uygulamanın otomatik işlerini başlatmaz. Webhook push'u veya preview deployment'ı (webhook `skipped_stopped` sonucuyla `202` döndürür), image otomatik güncellemesi, penceresi açılan bekleyen deployment, zamanlanmış komut ve zamanlanmış veritabanı yedeği bekler. Atlanan her iş, her durdurmada bir kez `skip_stopped_app` olarak denetim kaydına yazılır. El ile başlatılan bir deployment uygulamayı yeniden çalıştırır ve "durduruldu" durumunu kaldırır.

### Geri alma

`POST /api/deployments/{id}/rollback`, önceki bir deployment'ın image özeti, container ayarları ve ortam değişkenleriyle yeni bir deployment başlatır. Alan adları ve diğer [proxy ayarları](#uygulamalar) geri alınmaz, son kaydettiğiniz gibi kalır. Image'ı tag değil özet seçer. Bu yüzden tag değişse bile geri alma aynı image'ı çalıştırır. Image'ını çekmeden önce başarısız olan bir deployment'ın özeti yoktur. Bu deployment için geri alma isteği `409 rollback_unavailable` alır.

Geri alma, uygulamanın kaydedilen ayarlarını değiştirmez. Bu ayarlar çalışan deployment'ın ayarlarından farklıysa uygulama sayfasındaki bildirim, eski bir deployment'ın çalıştığını söyler. Uygulamanın `deploy_needed` ve `running_rollback` alanları `true` olur. Sonraki deployment kaydedilen ayarları yeniden çalıştırır.

Bir Git uygulamasını geri alma build yapmaz, build edilmiş image'ı yeniden başlatır. r3v3rs3, bir uygulamanın en yeni 5 deployment'ının ve çalışan deployment'ının image'larını saklar, daha eskilerini siler. Image'ı silinmiş bir deployment'a geri alma `the image ... is no longer present` mesajıyla başarısız olur.

Bir Compose uygulamasını geri alma, önceki deployment'ın kaydedilmiş commit'ini clone eder ve `docker compose up --build` komutunu o deployment'ın container ayarları ve ortam değişkenleriyle yeniden çalıştırır. Commit'ini kaydetmeden önce başarısız olan bir Compose deployment'ı için geri alma isteği `409 rollback_unavailable` alır.

### Dağıtım onayı ve dağıtım pencereleri

Bir uygulama manuel onay gerektirebilir veya dağıtımları planlı bir bakım penceresiyle sınırlandırabilir:
- `require_approval` (`bool`): `true` olduğunda, her yeni dağıtım (manuel, webhook, otomatik dağıtım veya geri alma) `pending_approval` durumuyla başlar ve `Edit` yetkisine sahip bir kullanıcı onaylayana kadar bekler.
- `deploy_window` (`Option<String>`): `HH:MM-HH:MM` formatında izin verilen UTC saat aralığı (ör. `02:00-05:00`). Tanımlandığında, bu aralık dışında tetiklenen dağıtımlar `pending_approval` durumuna geçer. `require_approval` `false` ise, UTC saati pencereye girdiğinde arka plan zamanlayıcısı dağıtımı otomatik olarak onaylar ve başlatır.

Bu iki ayar yalnızca dağıtımları bekletir. Alan adlarının veya diğer [proxy ayarlarının](#uygulamalar) değişikliği dağıtım gerektirmez. Bu yüzden `Edit` yetkisine sahip bir kullanıcı kaydettiği anda geçerli olur.

`POST /api/deployments/{id}/approve` bekleyen bir dağıtımı onaylar ve sürecini başlatır.
`POST /api/deployments/{id}/reject` bekleyen dağıtımı reddederek durumunu `cancelled` yapar.

## Webhook'lar

Webhook, Git sağlayıcısı bir push olayı gönderdiğinde uygulamayı deploy eder. `POST /api/apps/{id}/webhook_secret` uygulamanın secret'ını oluşturur ve onu bir kez döndürür. Secret 64 hex karakterdir ve r3v3rs3 onu `r3v3rs3.key` ile şifreler. İkinci bir çağrı yeni bir secret oluşturur ve eski secret hemen çalışmaz olur. `DELETE /api/apps/{id}/webhook_secret` webhook'u kapatır.

Sağlayıcı olaylarını yönetim API'sinin adresindeki `POST /hooks/apps/{id}` route'una gönderir. Bu route oturum istemez, çünkü her isteği kendi imzası doğrular. Yönetim API'si varsayılan olarak `127.0.0.1` üzerinde dinler, bu yüzden sağlayıcının API'ye ulaşacak bir yolu olmalıdır: herkese açık bir alan adının `/hooks/` yol önekini yönetim portuna gönderen bir proxy ekleyin ve yönetim API'sinin diğer yollarını kapalı tutun.

| Sağlayıcı           | Ayar                                                                                                                                                                                                                                                                                                                                                      |
|---------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| GitHub / GHCR       | **Payload URL** hook adresidir, **Content type** `application/json` değeridir, **Secret** secret'tır. GitHub gövdeyi `X-Hub-Signature-256` header'ında imzalar. Git push, Pull Request olaylarını ve GitHub Container Registry (`package` / `registry_package`) yayınlama olaylarını destekler.                                                           |
| Gitea, Forgejo      | **Target URL** hook adresidir, **POST Content Type** `application/json` değeridir, **Secret** secret'tır. Sağlayıcı gövdeyi `X-Gitea-Signature` veya `X-Forgejo-Signature` header'ında imzalar.                                                                                                                                                           |
| GitLab              | **URL** hook adresidir, **Secret token** secret'tır. GitLab secret'ın kendisini `X-Gitlab-Token` header'ında gönderir. **Push events** seçeneğini açın. Uygulamanın branch alanı bir tag adıysa **Tag push events** seçeneğini de açın. Merge Request olaylarını destekler.                                                                               |
| Docker Hub          | Webhook URL'i hook adresidir ve `X-Webhook-Token: <secret>` veya `Authorization: Bearer <secret>` header'ı kullanılır. Docker Hub `push_data` ve `repository` içeren JSON gövdesi gönderir.                                                                                                                                                               |
| Harbor              | Webhook URL'i hook adresidir ve `Authorization: Bearer <secret>` yetkilendirme header'ı kullanılır. Harbor kaynak etiketleri ve özetleriyle `PUSH_ARTIFACT` olayları gönderir.                                                                                                                                                                            |
| Quay                | Webhook URL'i hook adresidir ve `X-Webhook-Secret: <secret>` veya `X-Webhook-Token: <secret>` header'ı gönderilir. Quay `updated_tags` içeren bildirimler gönderir.                                                                                                                                                                                       |
| Başka bir gönderici | Gövdeyi secret ile HMAC-SHA256 kullanarak imzalayın (`X-Signature-256: sha256=<hex>`) veya secret belirtecini `Authorization: Bearer <secret>` ya da `X-Webhook-Token: <secret>` header'ı ile iletin. URL sorgu parametrelerindeki secret'lar reddedilir. Bir CI işi veya özel registry bu yöntemle sıfır kesintili blue-green deployment tetikleyebilir. |

Hangi istek deploy eder:

- Git veya Compose uygulaması, `ref` değeri `refs/heads/<branch>` veya `refs/tags/<branch>` olan bir push ile deploy olur. Burada `<branch>` uygulamanın branch alanıdır. Branch'i silen bir push deploy etmez.
- `tag_trigger` tanımlandığında (örneğin `v*` veya `release-*`), bu kalıba uyan bir etiket (tag) push edildiğinde otomatik olarak o etiket deploy edilir.
- `watch_paths` depodaki dosyaları veya dizinleri listeleyebilir (örneğin `["turn/", "Dockerfile"]`, en fazla 50). Bu durumda Git veya Compose uygulamasının branch push'u yalnız bir commit listelenen bir dosyayı ya da listelenen bir dizinin altındaki bir dosyayı eklediğinde, değiştirdiğinde veya sildiğinde deploy eder. Böylece birden çok uygulama aynı depoyu paylaşabilir. Payload'u değişen dosyaların tamamını listelemeyen bir push yine deploy eder: commit listesi göndermeyen bir gönderici veya 20 ya da daha fazla commit içeren bir push. Etiket push'ları ve elle başlatılan deployment'lar `watch_paths` alanına bakmaz. Uygulama formunda alanın adı **İzlenen Yollar** olur.
- `host_ports`, uygulama çalışırken sunucunun güvenlik duvarının açtığı portları listeler. Örneğin `["udp/3478", "udp/49160-49240"]` (en fazla 32, portlar 1-65535). TURN sunucusu gibi host ağındaki bir servisin bu alana ihtiyacı vardır, çünkü r3v3rs3 onun portlarını yönlendirmez. Alan yalnız [sunucu güvenlik duvarı](@/reference/firewall.tr.md) açıkken etki eder. Agent hedefindeki bir uygulama portları agent host'unda açar. Bunu yapamayan eski bir agent reddedilir ve hata mesajı yükseltilecek sürümü gösterir. Uygulama formunda alanın adı **Host Portları** olur.
- Geçici önizleme ortamları etkinleştirildiğinde (`preview`), Pull Request / Merge Request olayları izole bir önizleme uygulamasını (`<uygulama>-pr-<numara>`) otomatik olarak yönetir: `opened` veya `reopened` önizleme uygulamasını oluşturur ve ona özel bir alan adında deploy eder (`preview_deployed`), `synchronize` yeni commit'leri deploy eder ve `closed` önizleme uygulamasını yok ederek tüm kaynakları serbest bırakır (`preview_destroyed`).
- Image uygulaması, bir container registry (Docker Hub, GHCR, Harbor, Quay) veya genel webhook uygulamanın deposuna yeni bir push bildirdiğinde otomatik olarak sıfır kesintiyle (blue-green) güncellenir ve deploy edilir. Gönderilen etiket mevcut etiketle eşleşirse (örneğin `:latest`), yeni digest çekilerek sıfır kesintiyle devreye alınır. Eğer `tag_trigger` tanımlıysa (örneğin `v*` veya `release-*`) ve gelen etiket bu kalıba uyuyorsa, uygulamanın image referansı yeni etiketle güncellenir ve deploy edilir. Farklı bir depoya veya eşleşmeyen bir etikete ait push'lar güvenle yoksayılır (`ignored`).
- Başka bir göndericinin isteği gövdesi ne olursa olsun deploy eder. Tek istisna: gövde bir push ise (`ref` alanı olan bir JSON nesnesi), Git veya Compose uygulaması onu bir sağlayıcının push'u gibi denetler ve yukarıdaki branch, tag, silinen branch ve `watch_paths` kuralları uygulanır. İmza header'larının adları imzalı değildir, bu yüzden r3v3rs3 bir sağlayıcıyı başka bir göndericiden ayırmak için onlara güvenmez.
- Ping, başka bir branch'e push veya başka bir olay `200` ve `{"outcome": "ignored"}` yanıtını alır.
- Tekrarlanan istekler: imzalı bir istek (`X-Hub-Signature-256`, `X-Gitea-Signature`, `X-Forgejo-Signature`, `X-Signature-256`) bir kez kabul edilir. r3v3rs3 imzalı gövdeyi bellekte bir saat tutar ve aynı gövdeyle gelen ikinci isteğe, header'ları ne olursa olsun, `400 invalid_webhook_payload` yanıtını verir. Bu yüzden imza kullanan bir gönderici her deployment için farklı bir gövde göndermelidir (bir build numarası veya saat yeterlidir). Token'lı bir istek (`X-Gitlab-Token`, `X-Webhook-Token`, `X-Webhook-Secret`, `Authorization: Bearer`) aynı gövdeyi yeniden gönderebilir; r3v3rs3 onu yalnız aynı teslimat kimliğini (`X-GitHub-Delivery`, `X-GitLab-Event-UUID`, `X-Gitea-Delivery`, `X-Forgejo-Delivery`, `X-Delivery-Id`, `X-Request-Id`, `Idempotency-Key`) bir saat içinde yinelediğinde reddeder. Yalnız r3v3rs3'ün `200` veya `202` yanıtını verdiği istek hatırlanır: hata yanıtı alan bir istek aynı gövde ve aynı teslimat kimliğiyle yeniden gelebilir, bu yüzden Git sağlayıcısının yeniden denemesi reddedilmez. r3v3rs3 yeniden başlayınca iki liste de silinir. `X-Webhook-Timestamp` veya `X-Timestamp` değeri sunucu saatinden 5 dakikadan fazla farklı olan istek de reddedilir; bu header imzalı değildir, bu yüzden sahte bir isteği durdurmaz.

Deploy eden istek `200` ve `{"outcome": "deployed", "deployment": {...}}` (veya pull request'ler için `{"outcome": "preview_deployed", "deployment": {...}}`) yanıtını alır. Kapatılan bir pull request `200` ve `{"outcome": "preview_destroyed"}` yanıtını alır. Çalışan bir deployment sırasında gelen push `202` ve `{"outcome": "queued"}` yanıtını alır. Çalışan deployment bitince branch'in en son commit'iyle bir deployment daha başlar. Böylece kuyruktaki tek deployment aradaki bütün push'ları kapsar. r3v3rs3 kuyruğu bellekte tutar, bu yüzden yeniden başlatma kuyruğu siler.

| Durum kodu                    | Nedeni                                                                                                                                                                                      |
|-------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `400 invalid_webhook_payload` | GitHub, Gitea veya GitLab push'unun gövdesi JSON değildir, örneğin içerik türü `application/x-www-form-urlencoded` olduğunda.                                                               |
| `401 unauthorized`            | İmza yoktur veya yanlıştır.                                                                                                                                                                 |
| `404 id_not_found`            | Bu id ile bir uygulama yoktur veya uygulamanın webhook secret'ı yoktur.                                                                                                                     |
| `429`                         | İstemci art arda 10'dan fazla istek, bundan sonra da saniyede birden fazla istek gönderdi. `POST /hooks/apps/{id}` ve `GET /oauth/git/callback` bu limiti her istemci adresi için paylaşır. |
| `503 platform_disabled`       | Deploy platformu kapalıdır.                                                                                                                                                                 |

Gövde en fazla 5 MiB olabilir. Denetim kaydı, bir deployment başlatan veya kuyruğa alan her isteği göndericinin adresiyle ve hesapsız olarak kaydeder.

### Geçici Önizleme Ortamları (Pull Request'ler)

Git ve Compose uygulamaları için r3v3rs3, her pull request veya merge request için izole geçici önizleme ortamlarını otomatik olarak dağıtabilir.

- **WebUI'de Açma**: Uygulama ayarları formunda **Geçici Pull Request Önizleme Ortamları** seçeneğini işaretleyin.
- **Alan Adı Şablonu**: `{pr}` ve `{app}` yer tutucularını kullanarak isteğe bağlı bir alan adı kalıbı belirleyin (örn. `pr-{pr}.app.example.com`). Boş bırakıldığında r3v3rs3 uygulamanın birincil alan adını önekler (`pr-{pr}.<alan_adi>`) veya `pr-{pr}-{app}.localhost` kullanır.
- **Ortam Değişkenleri & Secret'lar**: Bir önizleme, ana uygulamanın secret olmayan ortam değişkenlerinin bir kopyasını alır. Ana uygulamanın secret değişkenlerini, ortam değişkeni gruplarını, ortamını, `git_config` env dosyasını ve veritabanını (`uses_database`) almaz, çünkü pull request'in kodunu çalıştırır. Önizlemenin ihtiyaç duyduğu değerleri önizleme uygulamasının kendisine ekleyin. Bir önizleme ana uygulamanın named volume'lerini, sabit host portunu, host firewall portlarını ve lifecycle hook'larını devralmaz. Böylece güvenilmeyen pull request kodu, production uygulamasının verisine erişemez, host portuyla çakışmaz, firewall portlarını açmaz ve deploy hook'larını çalıştırmaz.
- **Otomatik Yaşam Döngüsü**: Pull Request açıldığında veya yeniden açıldığında r3v3rs3 önizleme uygulamasını oluşturur ve trafiği ona yönlendirir. Pull request'e gönderilen yeni commit'ler güncellemeleri tetikler (`synchronize`). Pull Request kapatıldığında veya merge edildiğinde r3v3rs3 önizleme uygulamasını, konteynerlerini, proxy route'larını ve volume'lerini tamamen temizler. Ana uygulamayı sildiğinizde önizlemeleri de silinir. Bir önizlemenin işi sürerken (örneğin deployment'ı) bu silme `409 app_busy` yanıtını verir ve hiçbir şeyi silmez.

## Git sağlayıcıları

Git sağlayıcı bağlantısı, r3v3rs3'ün bir GitHub, GitLab veya Gitea hesabı adına çalışmasını sağlar. Bir admin bağlantıyı bir kez bağladıktan sonra uygulama formu o hesabın repository'lerini ve branch'lerini listeler. Deployment private bir repoyu bağlantının token'ıyla clone eder ve r3v3rs3 uygulamanın push webhook'unu repoya kurar. Bağlantılar sunucuya aittir: bir admin onları ekler, Edit izni olan her hesap onları uygulamalarında kullanır. Bağlantısı olmayan uygulama, repo adresi ve kendi Git token'ıyla çalışmaya devam eder.

GitHub bağlantısı, r3v3rs3'ün sizin için oluşturduğu bir GitHub App'tir. GitLab ve Gitea bağlantısı ise sağlayıcıda kaydettiğiniz bir OAuth uygulamasıdır.

### GitHub App oluşturma

**Git Sağlayıcıları** sayfasında sağlayıcı olarak GitHub'ı seçin ve bağlantıya bir ad verin. **Adres** alanını github.com için boş bırakın. GitHub Enterprise Server için sunucunun adresini girin. **Organizasyon** alanı, uygulamanın sahibi olacak GitHub organizasyonunu alır. Alanı boş bırakırsanız uygulama kendi hesabınızda oluşur.

**GitHub App oluştur** bir manifest'i GitHub'a gönderir. GitHub, ayarları doldurulmuş bir GitHub App oluşturma sayfası açar:

- Ad `r3v3rs3-<bağlantı adı>` olur ve 34 karakterde kesilir. GitHub'da her uygulama adı tek olmalıdır. Ad alınmışsa GitHub'da değiştirin.
- Uygulama private'tır, yani yalnız sahibinin hesabına kurulabilir.
- İzinler: Contents okuma, Metadata okuma ve repository webhook'larını yazma.
- Uygulamanın kendi webhook'u yoktur. r3v3rs3 her uygulamanın webhook'unu reposuna ayrıca kurar.

Uygulamayı GitHub'da oluşturduğunuzda GitHub tarayıcıyı callback adresine (`/oauth/git/callback`) bir kodla gönderir. r3v3rs3 kodu uygulamanın client id'si, client secret'ı ve private key'iyle değiştirir ve bağlantıyı kaydeder. Tarayıcı ardından uygulamanın kurulum sayfasına gider. State bir kez ve 10 dakika boyunca geçerlidir. Callback oturum istemez, çünkü oturum cookie'si başka bir siteden gelen yönlendirmeyle gönderilmez.

Kurulum sayfasında hesabı veya organizasyonu ve repository'leri seçin. GitHub tarayıcıyı **Git Sağlayıcıları** sayfasına döndürür. Sayfa uygulamanın kurulumunu GitHub'dan okur ve bağlantı **Bağlı** durumuna geçer. **Hesap** sütunu kurulumun hesabını gösterir. Kurulmamış bir bağlantıda **GitHub'da kur** kurulum sayfasını açar. **Adres** sütunundaki link uygulamanın GitHub sayfasını açar. Repo seçimini orada değiştirebilirsiniz.

GitHub, callback ve dönüş adreslerini uygulama oluştuğu andaki WebUI adresiyle saklar. WebUI adresi değişirse bu adresleri uygulamanın GitHub ayarlarında değiştirin.

r3v3rs3, client secret'ı ve private key'i `r3v3rs3.key` ile şifreler. Yönetim API'si onları hiçbir zaman döndürmez. Her GitHub isteği için r3v3rs3 private key ile imzalanmış bir JWT'yle bir installation token'ı alır. Token bir saat geçerlidir ve r3v3rs3 onu süresi dolmadan yeniler. Uygulama GitHub'da kaldırılırsa bağlantı **Yeniden bağlanın** durumuna geçer. **Yeniden bağlan** kurulum sayfasını açar. Bir GitHub App bağlantısında yalnız ad değişir.

### GitLab ve Gitea

Callback adresi, WebUI adresinin sonuna `/oauth/git/callback` eklenerek oluşur, örneğin `https://r3v3rs3.example.com/oauth/git/callback`. **Git Sağlayıcıları** sayfası bu adresi kullandığınız sayfaya göre gösterir. Sağlayıcı admin'in tarayıcısını bu adrese geri gönderir. Bu yüzden adres, genel adres değil, admin'in açtığı adres olmalıdır.

| Sağlayıcı | Yer                                                                                         | Ayarlar                                                                                                                                                                |
|-----------|---------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| GitLab    | **Preferences**, **Applications**, veya bir grubun ya da sunucunun **Applications** sayfası | **Redirect URI** callback adresidir. `api` scope'unu seçin ve **Confidential** seçeneğini açık bırakın.                                                                |
| Gitea     | **Settings**, **Applications**, **Manage OAuth2 Applications**                              | **Redirect URI** callback adresidir. **Confidential Client** seçeneğini açık bırakın. r3v3rs3 `read:repository`, `write:repository` ve `read:user` scope'larını ister. |

Sağlayıcı bir client id ve bir client secret gösterir. İkisini de **Git Sağlayıcıları** sayfasında ekleyin. GitLab bağlantısı, kendi GitLab'ınızın adresini girmezseniz `https://gitlab.com` kullanır. Gitea bağlantısı sunucusunun adresini ister. Sağlayıcı adresi `https://` kullanır. `http://` yalnız bir loopback adresinde kabul edilir.

### Bağlanma

Bir GitLab veya Gitea bağlantısının satırındaki **Bağlan** sağlayıcının yetkilendirme sayfasını açar. Hesap erişime izin verince sağlayıcı tarayıcıyı callback adresine geri gönderir ve r3v3rs3 kodu hesabın token'larıyla değiştirir. Yetkilendirme PKCE kullanır. State bir kez ve 10 dakika boyunca geçerlidir. Sağlayıcı yanıtta kendi adresini (`iss`) bildirirse bu adres bağlantının adresiyle aynı olmalıdır, farklıysa r3v3rs3 kodu reddeder. Sayfa **Bağlı** durumunu ve hesabın adını gösterir.

r3v3rs3, client secret'ı ve token'ları `r3v3rs3.key` ile şifreler. Yönetim API'si onları hiçbir zaman döndürmez. GitLab ve Gitea token'larının süresi dolar. Bu yüzden r3v3rs3 token'ı kullanmadan önce refresh token'ıyla yeniler. Sağlayıcı yenilemeyi reddederse bağlantı **Yeniden bağlanın** durumunu gösterir ve **Yeniden bağlan** bağlantıyı yeniden yetkilendirir. Bir bağlantının sağlayıcısını, adresini veya client id'sini değiştirmek de bağlantıyı koparır.

### Bağlantılı uygulamalar

Uygulama formundaki **Git sağlayıcı bağlantısı** seçimi bağlantıları listeler. Bağlı bir bağlantı seçilince form repository'leri listeler: GitLab ve Gitea hesabın son değişen repository'lerini, GitHub ise uygulamanın kurulduğu repository'leri gösterir. **Repository'lerde ara** bir repoyu adıyla bulur. Seçilen repo **Repository** adresini ve varsayılan branch'ini doldurur. Ardından **Branch** alanı reponun branch'lerini listeler. Repo adresi bağlantının sağlayıcısına ait olmalıdır.

Deployment ve geri alma, repoyu bağlantının güncel token'ıyla clone eder. GitHub installation token'ını `x-access-token` kullanıcısının parolası olarak, GitLab token'ı `oauth2` kullanıcısının parolası olarak, Gitea ise token'ı kullanıcı adı olarak alır.

### Bağlantının webhook'ları

**Ayarlar** sayfasında **Genel adres** alanını ayarlayın (`config.toml` içinde `public_url`), örneğin `https://deploy.example.com`. Git sağlayıcısı webhook isteklerini `<genel adres>/hooks/apps/{id}` adresine gönderir. Bu yüzden sağlayıcı o adrese ulaşabilmelidir. `/hooks/` önekinin proxy'si için [Webhook'lar](#webhook-lar) bölümüne bakın. Panelin passkey'leri yalnız genel adreste çalışır, ayrıntılar için [Passkey'in Adresi](@/reference/accounts.tr.md#passkey-in-adresi) bölümüne bakın.

Bağlantısı olan bir uygulama kaydedilince r3v3rs3, uygulamanın webhook secret'ı yoksa onu oluşturur ve repoya bir push webhook'u kurar. Uygulamanın reposu değişince, bağlantısı kaldırılınca veya uygulama silinince r3v3rs3 sağlayıcıdaki eski webhook'u siler. Yeni bir webhook secret'ı webhook'u yeniden kurar. **Webhook'u kapat** webhook'u sağlayıcıda siler.

Başarısız bir kurulum uygulamanın değişikliğini durdurmaz. Uygulama sayfasının **Webhook** bölümü nedeni gösterir. **Webhook'u yeniden kur** veya `POST /api/apps/{id}/hook`, uygulamanın eski webhook'unu siler ve onu yeniden kurar. Genel adres yoksa hiçbir webhook kurulmaz ve uygulama bu nedeni gösterir. `POST /api/apps/{id}/hook`, genel adres yoksa `409 public_url_missing`, bağlantısı olmayan uygulamada `400 invalid_git_connection` yanıtını verir. r3v3rs3'ün sağlayıcıda silemediği bir webhook orada kalır ve r3v3rs3'ten `404` alır.

Bir uygulamanın kullandığı bağlantı silinemez ve `409 git_connection_in_use` yanıtını alır. Bağlantıyı silmek sağlayıcıdaki yetkiyi kaldırmaz. GitHub App'i GitHub ayarlarında, GitLab veya Gitea OAuth uygulamasını sağlayıcıda silin.

## Bildirimler

"Ayarlar" sayfasındaki bildirim webhook'u platformun olaylarını da alır: her deployment için `deployment_started`, `deployment_running` ve `deployment_failed`, her agent hedefi için `agent_online` ve `agent_offline`, ve bir uygulama yapılandırılan CPU veya bellek uyarı eşiğini aştığında `app_alert`. JSON gövdesi için [Bildirimler](@/reference/certificates.tr.md#bildirimler) bölümüne bakın.

### Kaynak Uyarı Kuralları

Bir uygulama, formundaki **CPU Uyarı Eşiği (%)** ve **Bellek Uyarı Eşiği (MB)** alanlarında (veya `AppSpec` içindeki `alert_rules`) uyarı kuralları tanımlayabilir. Periyodik arka plan metrik toplaması sırasında (her 30 saniyede bir), r3v3rs3 container istatistiklerini yapılandırılan eşiklerle karşılaştırır. Kullanım bir eşiğe ulaştığında veya onu aştığında, webhook'a anlık değer ve eşik bilgisiyle bir `app_alert` bildirimi gönderilir. Bildirim kirliliğini önlemek amacıyla aynı uygulama ve metrik için tekrarlanan uyarılar 5 dakikalık bekleme süresiyle sınırlandırılır.

### Konteyner Kaynak Sınırları ve Dikey Ölçekleme

Uygulamalar ve veritabanları, bellek sızıntılarının veya aşırı CPU tüketen işlemlerin sunucu kaynaklarını kilitlemesini önlemek için ayrıntılı donanım kotaları tanımlayabilir:

- **Bellek Sınırı (MB)** (`memory_mb`): Container için azami bellek tahsisi. Boş bırakıldığında sınır konmaz.
- **Swap Sınırı (MB)** (`swap_mb`): Bellek sınırına ek olarak izin verilen swap bellek miktarı. `0` girildiğinde container için swap tamamen devre dışı bırakılır. Boş bırakıldığında Docker motoru varsayılanı geçerlidir.
- **CPU Sınırı** (`cpus`): Kesirli veya tam CPU çekirdek kotası, örneğin 1.5 çekirdek için `1.5`.
- **Dinamik Dikey Ölçekleme (Vertical Scaling)**: WebUI veya `PUT /api/apps/{id}` üzerinden kaynak sınırları güncellendiğinde, r3v3rs3 çalışan container'ın cgroup ayarlarını kesinti olmadan veya container'ı yeniden başlatmadan anında günceller. Bu, yerel target'ta yeni veya değişen bir sınır için geçerlidir. Kaldırılan bir işlem sınırı (`pids_limit`) da hemen uygulanır. Kaldırılan bir bellek, swap veya CPU sınırı ve agent target'ındaki bir uygulama için deployment gerekir.
- **OOM Koruması ve Eşik Uyarıları**: Bir container'a bellek sınırı tanımlandığında, r3v3rs3 30 saniyelik periyodik kontrollerde bellek doluluğunu izler ve kullanım %90'a ulaştığında webhook'a `app_alert` (OOM uyarısı) iletir. Container çekirdek OOM killer tarafından sonlandırılırsa anında `oom_killed` uyarısı gönderilir.

### Konteyner Kaynak Kısıtlama & OOM Teşhisleri

Konteynerlerin sessizce bellek yetersizliği (OOM Killer) nedeniyle çökmesini veya aşırı CPU kota kısıtlaması (throttling) nedeniyle gecikme yaşamasını önlemek için, r3v3rs3 Docker Engine stats API üzerinden Linux kernel cgroup metriklerini toplar:

- **CPU CFS Kota Kısıtlaması (Throttling)**: Kısıtlanan CPU periyotlarının yüzdesini (`cpu_throttled_percent`), kısıtlanan periyot adedini ve toplam kısıtlanan süreyi milisaniye cinsinden (`cpu_throttled_time_ms`) hesaplar.
- **Bellek Doygunluğu ve Hata Sayacı**: Tanımlanan limite karşı aktif bellek doluluk oranını ve bellek tahsis hata sayısını (`failcnt` / `oom_kills`) izler.
- **Otomatik Sağlık Durumu**: Konteyner kaynak durumunu `healthy`, `throttled_warning` (>= %20 kısıtlama), `throttled_critical` (>= %50 kısıtlama), `oom_risk` (>= %90 bellek doluluğu veya tahsis hatası) ve `oom_killed` (çıkış kodu 137 veya OOM flag'i) durumlarına ayırır.
- **WebUI Teşhis Kartı**: Uygulama görünümünde metrikler panelinin altında canlı tanılama rozeti, sayaçlar ve pratik çözüm önerileriyle görüntülenir.
- **REST API Endpoint'i**: `GET /api/apps/{id}/diagnostics` uç noktası tam `AppResourceDiagnostics` modelini döner. Bu sunucuda çalışan bir container'ın istatistikleri okunamazsa endpoint sağlıklı durum yerine hata yanıtı verir.
- **%100 MCP & CLI Parity**: `get_app_resource_diagnostics` MCP aracı veya CLI komutu ile doğrudan sorgulanabilir:
  ```bash
  r3 app get-resource-diagnostics <APP_ID>
  ```

### Dağıtım Yaşam Döngüsü Kancaları & Veritabanı Geçiş Koşucusu (Lifecycle Hooks & Migration Runner)

r3v3rs3, dağıtım aşamalarında veritabanı geçişlerini (migration), şema doğrulamalarını veya önbellek ısıtma rutinlerini otomatik yürütmek için yaşam döngüsü kancalarını destekler:

- **Dağıtım Öncesi Kancası (Pre-Deploy Hook)** (`lifecycle_hooks.pre_deploy`): Eski çalışan container'lar durdurulmadan ve trafik yönlendirilmeden önce, yeni çekilen veya derlenen imajdan oluşturulan geçici bir container içinde çalıştırılır.
  - Uygulama container'ı ile aynı ortam değişkenlerini, veritabanı bağlantılarını (`uses_database`), ağları ve kalıcı birimleri (volumes) devralır.
  - Kanca komutu başarısız olursa (sıfır dışı exit code), dağıtım derhal iptal edilir, hata çıktısı dağıtım günlüğüne kaydedilir ve mevcut çalışan sürüm kesintisiz hizmet vermeye devam eder (sıfır kesintili geri alma koruması).
  - Örnek komutlar: `php artisan migrate --force`, `npx prisma migrate deploy`, `alembic upgrade head`.
  - Compose uygulamasında komut, yeni deployment'ın servisleri başlamadan önce `docker compose run` ile ana trafik servisinin tek seferlik bir container'ında çalışır. r3v3rs3 önce o servisin image'ını derler. Container o servisin ortam değişkenlerini, network'lerini ve volume'lerini alır. Image'ında `/bin/sh` bulunmalıdır. Dosyadaki diğer servisler komut için başlatılmaz. Bu yüzden komutun ihtiyaç duyduğu bir servis, örneğin aynı Compose dosyasındaki bir veritabanı, yalnız önceki bir deployment onu çalıştırıyorsa yanıt verir. Komut ve image derlemesi 30 dakikalık tek bir sınırı paylaşır. Birden fazla target varsa komut bir kez, ilk target'ta çalışır.
  - Bu komutu kullanan ve agent target'ında çalışan bir Compose uygulaması, 3.10.3 veya sonraki sürümde bir agent ister. Eski agent bu isteği tanımaz, bu yüzden deployment agent güncellenene kadar başarısız olur. Komutu olmayan bir uygulama eski agent'ta önceki gibi deploy edilir.
- **Dağıtım Sonrası Kancası (Post-Deploy Hook)** (`lifecycle_hooks.post_deploy`): Yeni servis sağlık kontrollerini geçip trafiğe açıldıktan sonra çalışan container içinde yürütülür.
  - Önbellek temizleme/ısıtma, arama indeksi güncelleme veya harici bildirim gönderme senaryoları için idealdir.
  - Örnek komutlar: `curl -s http://localhost/warmup`, `php artisan config:cache`.
- **%100 MCP & CLI Paritesi**: Yaşam döngüsü kancaları WebUI üzerinden (uygulama formundaki "Dağıtım Yaşam Döngüsü Kancaları" kartı), `GET /api/apps/{id}/hooks` (MCP `get_app_hooks`) ile okunur ve `PUT /api/apps/{id}/hooks` (MCP `update_app_hooks`) ile değiştirilir. Güncelleme iki kancayı birlikte değiştirir. İstekte olmayan kanca silinir. Boş istek iki kancayı da siler. CLI aynı işlemleri kullanır:
  ```bash
  # Mevcut yaşam döngüsü kancalarını görüntüleme (kanca yoksa {})
  r3 app get-hooks <APP_ID>

  # Pre-deploy ve post-deploy kancalarını yapılandırma
  r3 app update-hooks <APP_ID> --pre-deploy "npx prisma migrate deploy" --post-deploy "curl -s http://localhost/warmup"

  # İki kancayı da silme
  r3 app update-hooks <APP_ID>
  ```

## Giden Webhook'lar & Olay Bildirimleri

Platform, sistemde meydana gelen olayları harici izleme, bildirim ve otomasyon servislerine (Slack, Discord, PagerDuty, n8n, Datadog veya özel web servisleri) gerçek zamanlı olarak iletmek için merkezi bir giden webhook motoru içerir. Ayarlar sayfasındaki tekli bildirim webhook'undan farklı olarak, giden webhook yöneticisi birden fazla uç noktayı, ayrıntılı olay aboneliklerini, özel HTTP başlıklarını, şifreli imzalama anahtarlarını ve anında test gönderimini destekler.

### Olay Kategorileri ve Türleri

Yöneticiler, her webhook hedefi için dört ana kategori altında sunulan 14 olay türünden istediklerini seçerek abone olabilir:

| Kategori                     | Olay Kodu                 | Açıklama                                                                                  |
|------------------------------|---------------------------|-------------------------------------------------------------------------------------------|
| **Deployment'lar**           | `deploy.success`          | Uygulama deployment'ı başarıyla tamamlandı ve container sağlıklı.                         |
|                              | `deploy.failure`          | Uygulama deployment'ı derleme, çekme veya başlatma sırasında başarısız oldu.              |
|                              | `deploy.pending_approval` | Deployment oluşturuldu ancak manuel onay bekliyor.                                        |
|                              | `app.crashed`             | Uygulama container'ı sıfır dışı bir çıkış koduyla beklenmedik şekilde çöktü veya kapandı. |
|                              | `app.cpu_throttled`       | Konteyner CPU CFS kota kısıtlama oranı uyarı eşiğini aştı.                                |
| **Veritabanları & Yedekler** | `backup.success`          | Veritabanı yedeği başarıyla alındı ve yerel diske kaydedildi.                             |
|                              | `backup.failure`          | Veritabanı dump alma veya yedekleme işlemi başarısız oldu.                                |
|                              | `backup.upload_failed`    | Veritabanı yedeğinin uzak depoya (S3/R2/SFTP) yüklenmesi başarısız oldu.                  |
|                              | `backup.restored`         | Veritabanı yerel veya uzak yedek snapshot'ından başarıyla geri yüklendi.                  |
| **Güvenlik & Sertifikalar**  | `cert.expiring`           | TLS sertifikasının süresinin dolmasına 30 günden az kaldı.                                |
|                              | `cert.renewed`            | TLS sertifikası ACME üzerinden başarıyla yenilendi.                                       |
|                              | `cert.renewal_failed`     | TLS sertifikası yenileme denemesi başarısız oldu.                                         |
|                              | `security.ip_banned`      | İstemci IP adresi hız sınırı veya güvenlik kuralı nedeniyle yasaklandı.                   |
| **Sistem & Düğümler**        | `target.offline`          | Agent düğümü kalp atışı göndermeyi durdurdu ve çevrimdışı olarak işaretlendi.             |
|                              | `system.disk_pressure`    | Hedef düğüm disk doluluk oranı uyarı eşiğini aştı.                                        |
|                              | `system.oom_kill`         | Konteyner çekirdek OOM killer tarafından sonlandırıldı veya bellek tükendi.               |
| **Sistem**                   | `test.ping`               | WebUI veya API üzerinden manuel olarak gönderilen test ping'i.                            |

### Yük Formatı ve Başlıklar

Webhook'lar standart bir zarf formatında `Content-Type: application/json` başlığıyla HTTP `POST` istekleri gönderir:

```json
{
  "id": "del_01j...",
  "event": "deploy.success",
  "created_at": "2026-10-21T21:40:00Z",
  "timestamp": 1792618800,
  "summary": "Deployment running: my-app (prod)",
  "data": {
    "app_id": "app_01j...",
    "app_name": "my-app",
    "deployment_id": "dep_01j...",
    "environment": "production"
  }
}
```

İletim aşağıdaki HTTP başlıklarını içerir:
- `Content-Type: application/json`
- `User-Agent: r3v3rs3-Webhook/2.0`
- `X-R3v3rs3-Event`: Olay kodu (örn. `deploy.success`).
- `X-R3v3rs3-Delivery`: Benzersiz UUID iletim tanıtıcısı.
- `X-R3v3rs3-Signature`: Webhook imzalama anahtarı tanımlanmışsa `sha256=<hex_digest>` biçiminde HMAC-SHA256 imzası.

Alıcılar, istek gövdesinin HMAC-SHA256 özetini yapılandırılan gizli anahtar ile hesaplayıp `X-R3v3rs3-Signature` başlığındaki hex özetiyle sabit zamanlı karşılaştırma (constant-time comparison) yaparak isteğin r3v3rs3'ten geldiğini doğrulayabilir.

İmzalama anahtarı olan bir webhook hiçbir zaman imzasız gönderilmez. r3v3rs3 kayıtlı anahtarı açamazsa (örneğin anahtar dosyası kaybolduğunda) o webhook'a olay göndermez ve sebebi sunucu log'una yazar. Böyle bir webhook'un **Test** işlemi istek göndermez ve anahtarın açılamadığını bildirir. Düzeltmek için webhook'un anahtarını yeniden kaydedin.

### Gizli Anahtar Şifreleme ve Güvenlik

Webhook imzalama anahtarları, platformun zarf şifrelemesi kullanılarak `r3v3rs3.key` ile disk üzerinde AES-256-GCM ile şifrelenir. Düz metin anahtar asla API'den döndürülmez veya denetim günlüklerine yazılmaz. Platform ana anahtarı döndürüldüğünde (key rotation), yapılandırılmış tüm webhook anahtarları otomatik olarak yeni anahtarla yeniden mühürlenir.

Webhook servisleri kanalın token'ını çoğu zaman URL'nin yoluna veya sorgusuna koyar. Bu yüzden sunucu log'u ve denetim kaydı bir webhook'un URL'sinden yalnız şemayı, host'u ve portu yazar (örneğin `https://hooks.example.com`). URL'nin tamamı yalnız kayıtlı webhook ayarında durur.

### Gönderim, Yeniden Deneme ve Eşzamanlılık

Giden webhook'lar, yavaş uç noktaların neden olabileceği sıra başı engellemelerini (head-of-line blocking) önlemek için tüm hedeflere eşzamanlı olarak iletilir. Gönderimler otomatik yeniden deneme mantığıyla korunur:
- 2xx HTTP durum kodları başarılı gönderim sayılır.
- Uç nokta yeniden denenebilir bir durum kodu (429 Too Many Requests veya 5xx sunucu hataları) döndürürse ya da ağ veya zaman aşımı hatası oluşursa, r3v3rs3 isteği en fazla 3 kez yeniden dener (1. deneme hemen, 2. deneme 1 saniye sonra, 3. deneme 2 saniye sonra).
- Kalıcı istemci hataları (429 hariç HTTP 4xx) ve kısıtlanmış veya geçersiz hedef adresleri yeniden denenmez.
- r3v3rs3 hedefi bağlanırken yeniden denetler: DNS yanıtı loopback, özel ağ, link-local veya cloud metadata adresi olan bir host adına istek göndermez. Test gönderimi bunu gönderim hatası olarak bildirir.

## Yönlendirme

Platform, en az bir alan adı olan her çalışan uygulama için bir proxy ekler. Bu proxy'ler [servis keşfinin](@/reference/discovery.tr.md) `Platform` sağlayıcısından gelir ve proxy listesi sağlayıcının durumunu gösterir. Her proxy:

- uygulamanın **Portlar** alanlarında seçtiği portlarda dinler; seçim yoksa `proxy_ports` portlarını, o ayar da boşsa tüm HTTP ve HTTPS portlarını kullanır,
- uygulamanın alan adlarına yanıt verir,
- istekleri container'ın `127.0.0.1` üzerindeki dışarı açılmış portuna gönderir,
- istemcinin `Host` header'ını korur, böylece uygulama loopback adresini değil kendi alan adını görür ([Host header'ı](@/reference/proxies.tr.md#host-header-i)),
- sertifikasını `acme` ACME kaydından, kaydın hesabı, challenge'ı ve DNS sağlayıcısı ile alır. [ACME sertifikaları](@/reference/discovery.tr.md#acme-sertifikalari) kuralları geçerlidir.

Alan adı olmayan bir uygulama proxy almaz. Container'ı olmayan veya durmuş olan çalışan bir deployment, sağlayıcı durumunda bir sorun olarak görünür. r3v3rs3 container'ları 15 saniyede bir okur. Bu yüzden Docker'ın yeni bir portta yeniden başlattığı container yönlendirmesini geri alır.

### Uygulamanın proxy ayarları

Uygulama proxy'sinin ayarları iki yerden gelir:

- **Uygulama**; adı, alan adlarını, ana alan adını, portları, route'ları, yük dengelemeyi, sticky session'ı, bot engelleyiciyi, gRPC-Web'i, sıkıştırmayı, istek timeout'unu ve sağlık kontrolü yolunu belirler. Bu alanlar proxy'de salt okunurdur. Bunları uygulama sayfasından, `update_app` aracıyla veya `r3 app update` komutuyla değiştirin.
- **Proxy** diğer bütün ayarları alır: IP filtresi, kimlik doğrulama, erişim listesi, rate limit, eşzamanlı istek sınırı, header kuralları, cache, yönlendirme kuralları, maksimum gövde boyutu, yeniden deneme, circuit breaker, bağlantı timeout'u, sağlık kontrolünün süreleri ve sınırları, bakım modu, hata sayfaları, istemci IP'si, HTTPS'e yönlendirme, h2c ve akış önceliklendirme. Bunları proxy'nin sayfasından, `PUT /api/proxies/{id}` isteğiyle, `update_proxy` MCP aracıyla veya `r3 proxy update` komutuyla değiştirin.

Proxy'deki bir değişiklik hemen uygulanır ve deployment gerektirmez. r3v3rs3 değişikliği uygulamayla birlikte saklar ve uygulamayı her yayınladığında proxy'ye ekler. Bu yüzden ayar; deployment, geri alma ve yeniden başlatma sonrasında kalır. Uygulamayı sildiğinizde proxy ayarları da silinir.

- Uygulamadan gelen bir alanı değiştiren güncelleme `400 app_proxy_field_locked` ile reddedilir ve mesaj alanın adını verir. Upstream için istemci sertifikası da aynı şekilde reddedilir.
- Uygulamanın iframe koruması proxy'ye header kuralları ekler. Aynı header'ı ayarlayan veya kaldıran kendi kuralınız, uygulamanın kuralının yerini alır.
- [Pull request önizlemesinin](#gecici-onizleme-ortamlari-pull-request-ler) proxy'si, ait olduğu uygulamanın proxy ayarlarını kullanır. Bu yüzden parola isteyen bir uygulamanın önizlemesi de parola ister. Önizlemenin proxy'si salt okunurdur.
- Durdurulmuş bir uygulama, proxy'nin bakım modu ne olursa olsun kendi bakım sayfasını gösterir. Uygulama başlayınca sizin bakım modu ayarınız yeniden geçerli olur.
- Bir uygulamanın proxy ayarlarının kullandığı erişim listesi veya hata sayfası teması silinemez. Bu kural, uygulamanın çalışan bir deployment'ı yokken de geçerlidir.
- r3v3rs3 saklanan ayarları okuyamazsa uygulamayı bu ayarlar olmadan yayınlamaz. Mevcut proxy'ler olduğu gibi kalır ve sağlayıcı durumunda hata görünür.

## Uygulamayı silme

`DELETE /api/apps/{id}` uygulamanın container'larını, ağını ve build edilmiş image'larını durdurup siler, proxy'sini kaldırır, ortam değişkenlerini ve deployment'larını siler. Adlandırılmış volume'lar kalır. Container'ların isimsiz volume'ları container'larla birlikte silinir. Compose uygulamasında `docker compose down` çalıştırır, projenin build ettiği image'ları ve checkout'u siler. Compose projesinin volume'ları kalır.

## Agent hedefleri

Agent hedefi, uygulamaları uzak bir sunucuda çalıştırır. Bu sunucu `r3-server agent` komutunu çalıştırır. Agent, bu sunucunun (master'ın) agent portuna bağlanır ve master'ın isteklerini kendi Docker Engine'inde çalıştırır. Agent hiçbir port açmaz: master'a kendisi bağlanır ve bir uygulamaya giden her istek bu bağlantı üzerinden gelir. Uzak sunucu NAT arkasında olabilir.

### Agent portunu açma

`[platform]` bölümünde `agent_port` değerini ayarlayın ve sunucuyu yeniden başlatın. Master, `agent_port` ile ilk başlangıçta yapılandırma dizinindeki `certs/agent/` altında agent CA'sını ve kendi agent sunucu sertifikasını oluşturur. Agent portu sertifika listesindeki bir sertifikayı değil, bu CA'yı kullanır. `certs/agent/` dizininin yedeğini saklayın, çünkü yeni bir agent CA'sı bütün agent'ların yeniden kaydolmasını gerektirir. Firewall'da portu agent'ların adreslerine açın.

### Hedef ekleme

**Hedefler** sayfasındaki **Agent hedefi ekle** formu veya `{"name": "edge-1"}` gövdeli `POST /api/targets` isteği bir hedef ekler ve kayıt token'ını bir kez gösterir. Token `<secret>.<ca hash>` biçimindedir. CA hash'i, agent'ın ilk bağlantıda master'ı tanımasını sağlar. Bu yüzden kayıt için CA dosyası gerekmez ve bağlantı araya giren biri tarafından dinlenemez. Token tek bir agent'ı kaydeder: agent bir sertifika imzalama isteği (CSR) gönderir, master onu agent CA'sı ile imzalar ve token'ı siler. Agent bundan sonra kendi istemci sertifikasıyla bağlanır.

### Agent'ı kurma

Uzak sunucuda Docker Engine, Compose uygulamaları için de Compose eklentili `docker` binary'si gerekir. `git` gerekmez, çünkü master repoyu clone eder ve dosyaları agent'a gönderir.

**Hedefler** sayfası kurulum komutunu master adresiyle gösterir. Script `--token` verilmeden çalıştırıldığında kayıt token'ını terminalden gizli (echo olmadan) ister, böylece secret süreç argümanlarında veya shell geçmişinde görünmez. systemd kullanan bir Linux sunucusunda `install.sh` ile:

```sh
curl -fsSL https://raw.githubusercontent.com/KilimcininKorOglu/r3v3rs3/main/install.sh | sudo bash -s -- --agent --master master.example.com:9443
```

Script binary'yi kurar, `/var/lib/r3v3rs3-agent` veri dizinini kullanan `r3-agent` systemd servisini oluşturur, agent kaydolana kadar bekler ve sonra token'ı siler. Token unit dosyasına hiç yazılmaz. Güncellemek için script'i `--agent` ile yeniden çalıştırın. Kayıtlı bir agent token istemez. Yeni bir token ile script agent'ı yeniden kaydeder. Bu kayıt başarısız olursa önceki kimliği geri yükler.

| Seçenek       | Ortam değişkeni           | Varsayılan                            | Açıklama                                                                              |
|---------------|---------------------------|---------------------------------------|---------------------------------------------------------------------------------------|
| `--master`    | `R3V3RS3_AGENT_MASTER`    |                                       | Master'ın agent portu, `HOST:PORT` biçiminde.                                         |
| `--token`     | `R3V3RS3_AGENT_TOKEN`     |                                       | Kayıt token'ı. Yalnız ilk başlangıçta gerekir. Kayıtlı bir agent bu değeri kullanmaz. |
| `--data-dir`  | `R3V3RS3_AGENT_DATA_DIR`  | kullanıcının veri dizinindeki `agent` | Agent'ın key'i, sertifikası ve Compose dosyaları.                                     |
| `--docker`    | `R3V3RS3_AGENT_DOCKER`    | `unix:///var/run/docker.sock`         | Agent host'unun Docker Engine API'si.                                                 |
| `--log-level` | `R3V3RS3_AGENT_LOG_LEVEL` | `info`                                | Log seviyesi.                                                                         |

Veri dizini `agent.key` (mod `0600`), `agent.pem`, `ca.pem`, `target` dosyalarını ve `compose/` dizinini içerir. Agent SIGINT ile düzgün kapanır.

### Agent'taki uygulamalar

`target` değeri bir agent hedefinin id'si olan uygulama, her kaynak türüyle o hedefte çalışır:

- Image uygulaması image'ını agent host'unda pull eder.
- Git uygulaması master'da clone edilir. Master build context'i agent'a gönderir ve image'ı agent host'unun Docker Engine'i build eder.
- Compose uygulaması master'da clone edilir ve override dosyasını da master yazar. Master deployment dizinini agent'a gönderir. Agent dizini kendi veri dizinindeki `compose/<app id>/<deployment id>/` altına açar ve `docker compose` komutunu orada çalıştırır.

Container'lar portlarını agent host'unun `127.0.0.1` adresinde publish eder. Master her böyle port için kendi `127.0.0.1` adresinde bir forwarder açar. Uygulamanın route'u ve sağlık kontrolü bu forwarder'ı kullanır. Forwarder'a gelen her bağlantı, agent bağlantısı üzerinden agent host'undaki porta bir tunnel açar. Bu yüzden HTTP/1.1, HTTP/2 ve WebSocket değişmeden çalışır.

Agent her isteği yeniden kontrol eder. Yalnız platform etiketi olan container'ları, adı `r3v3rs3-` ile başlayan ağları ve Compose projelerini ve adı `r3v3rs3/` ile başlayan image'ları değiştirir. Her container ayarını da doğrular. Agent host'unda da Compose dosyası kısıtlanmaz. Bu yüzden Edit izni olan bir hesap, bir Compose uygulaması üzerinden agent host'unu ele geçirebilir.

### Bağlantısı kopan agent'lar

Master her agent'a 10 saniyede bir ping gönderir. Bağlantısını kapatan veya bir ping'e 20 saniye içinde yanıt vermeyen agent bağlı değil sayılır. Hedefi bağlı olmayan bir uygulamada:

- route kalır ve `502` yanıtı verir,
- bir deployment `the agent of the target is not connected` mesajıyla başarısız olur,
- log isteği `503 agent_offline` yanıtını alır.

Agent, 1 saniyeden 60 saniyeye kadar uzayan bir beklemeden sonra yeniden bağlanır. Agent geri gelince uygulamalarının route'ları 15 saniye içinde yeniden çalışır.

Platform ayarları kaydedilince master agent bağlantılarını kapatır ve agent portunu yeniden açar. Ardından agent'lar kendiliğinden yeniden bağlanır. O zamana kadar agent hedeflerindeki uygulamalar `502` yanıtı verir. r3v3rs3 bu durum için `agent_offline` bildirimi göndermez, ancak agent geri gelince `agent_online` bildirimi gönderir.

### Agent'ı değiştirme veya silme

**Hedefler** sayfasındaki **Yeni token** işlemi veya `POST /api/targets/{id}/token` isteği, hedefe yeni bir kayıt token'ı verir. Kayıtlı agent, başka bir agent bu token ile kaydolana kadar çalışmaya devam eder. Sonra master eski agent'ın bağlantısını keser ve sertifikasını reddeder. Bu işlemi bir hedefi yeni bir sunucuya taşımak veya kaybolan bir agent key'inin yerine yenisini almak için kullanın.

`DELETE /api/targets/{id}`, uygulaması olmayan bir hedefi siler ve agent'ının bağlantısını keser. Uygulaması olan hedef `409 target_in_use`, yerel hedef `403 target_read_only` yanıtını alır. Sertifikası hiçbir hedefe ait olmayan agent log'a `the master closed the connection before its first request` yazar ve bağlanmayı denemeye devam eder.

### Agent'a Uzaktan Kendi Başına Güncelleme

Master sunucu yeni bir sürüme güncellendiğinde, güncel `r3-server` çalıştırılabilir ikili dosyasını bağlı agent host'larına itebilir:

- **Otomatik Güncelleme**: Sürümü master sürümünden eski olan bir agent bağlandığında, master yeni ikili dosyayı çoklu TLS bağlantısı üzerinden otomatik olarak iter. Agent ikili dosyayı alır, diskteki çalıştırılabilir dosyasını yenisiyle değiştirir ve temiz bir şekilde yeniden başlar (systemd aracılığıyla).
- **Elle Güncelleme**: **Hedefler** sayfasında bir admin, bağlı bir agent satırındaki **Güncelle** butonuna veya eski sürümlü bağlı hedeflerin tümüne en son ikili dosyayı itmek için **Tüm Agent'ları Güncelle** butonuna tıklayabilir.
- **Yönetim API'si**: `POST /api/targets/{id}/upgrade` belirli bir agent'a güncellemeyi iter, `POST /api/targets/upgrade` ise tüm eski sürümlü bağlı agent'ları günceller.

### Bağlantı Kalitesi, Gecikme Matrisi & Dinamik Yük Dengeleme Ağırlık Azaltma

Master ile bağlı her Agent arasında r3v3rs3, çoklanmış (multiplexed) mTLS tünelinin canlı ağ sağlığını kesintisiz olarak izler:

- **Periyodik RTT & Gecikme Takibi**: Her kalp atışı (heartbeat ping, varsayılan 10 saniye) gidiş-dönüş süresini (RTT) mikrosaniye hassasiyetinde ölçer. Son 15 gecikme örneği bir kayan pencerede tutularak gecikme sapması (jitter) ve paket kaybı yüzdesi dinamik olarak hesaplanır.
- **Bağlantı Kalitesi Sınıflandırması**:
  - `Kusursuz` (Yeşil): RTT <= 50ms, jitter <= 15ms, kayıp <= %2. Tam %100 yük dengeleme kapasitesi.
  - `İyi` (Mavi): RTT <= 150ms, jitter <= 40ms, kayıp <= %10. Tam %100 kapasite.
  - `Bozulmuş` (Kehribar): RTT <= 350ms, jitter <= 80ms, kayıp <= %25. Trafik payı otomatik olarak %50'ye düşürülür (`weight = 5`).
  - `Kritik / Zayıf` (Kırmızı): RTT > 350ms, jitter > 80ms veya kayıp > %25. Trafik payı kritik %10 seviyesine indirilir (`weight = 1`).
  - `Çevrimdışı` (Gri): Agent bağlantısı koptu veya zaman aşımı süresinde yanıt vermedi. Ağırlık `0` değerine çekilir.
- **Dinamik Yük Dengeleme Ağırlık Azaltma (Dynamic De-weighting)**: Bozulmuş veya kritik durumdaki Agent düğümlerinde çalışan konteynerlere, r3v3rs3'ün ağırlıklı round robin ve en az bağlantı (least connections) motoru üzerinden oransal olarak çok daha az trafik iletilir; böylece yavaşlayan veya paket kaybeden sunucular son kullanıcı deneyimini bozmaz.
- **WebUI Canlı Kıvılcım Çizgisi (Sparkline) & Metrikler**: **Düğümler (Targets)** sayfası her düğüm için anlık bağlantı kalitesi rozeti, güncel RTT gecikmesi, jitter sapması, paket kaybı, dinamik kapasite rozeti ve son pingleme trendini gösteren mini SVG kıvılcım grafiği sunar.

### Çoklu Hedef Replika Dağıtımı

Bir uygulama, aynı anda birden fazla agent hedefi ve yerel hedef üzerinde replikalar halinde dağıtılabilir:

- `AppSpec` içinde `targets` alanına hedef ID'leri listesi verilir (örn. `["local", "edge-1", "edge-2"]`). Her ID var olan bir hedefi göstermelidir: bilinmeyen bir ID `404 id_not_found` ile reddedilir. Uygulamanın bir işi sürerken listeyi değiştirmek `409 app_busy` yanıtını verir.
- Bir uygulamanın listesindeki hedef silinemez (`409 target_in_use`). Bir hedefi listeden çıkardığınızda uygulamanın container'ları sonraki deployment'a kadar o hedefte kalır. O deployment container'ları siler ve hedef o zamana kadar kullanımda sayılır. O deployment sırasında hedefin agent'ı çevrimdışıysa container'lar hedefte kalır ve sunucu log'u başarısız temizliği yazar.
- İsteğe bağlı olarak `load_balancing` (`round_robin`, `least_conn`, `random`, `first` veya `client_ip_hash`) ve `sticky` çerez oturumu (sticky session) ayarları seçilebilir.
- Bir deployment çalıştığında, master tüm belirtilen hedeflerde imajı hazırlar, konteyneri başlatır ve sağlık kontrollerini bekler.
- Uzak agent portları master üzerinde loopback forwarder ile eşlenir ve master'ın ters proxysi seçilen yük dengeleme algoritmasıyla trafiği tüm etkin replikalar arasında otomatik dengeler.
- Herhangi bir agent geçici olarak çevrimdışı kalırsa, master trafiği diğer sağlıklı replikalar arasında yönlendirmeye devam eder.
- **Aktif Sağlık Kontrolleri & Outlier Tespiti**: Bir uygulama `health_check_path` tanımladığında, r3v3rs3 her 10 saniyede bir HTTP üzerinden tüm replikaları periyodik olarak sorgular. Açık bir HTTP kontrol yolu belirtilmeyen çoklu replikalı uygulamalarda ise her 10 saniyede bir aktif TCP bağlantı yoklaması yapılır. Devre kesici (circuit breaker) ve anomali tespiti (10 saniyelik pencerede %50 hata oranı eşiği), arızalanan replikaları 30 saniye boyunca otomatik olarak devreden çıkararak trafiği yalnızca sağlıklı düğümlere yönlendirir.
- **Düğüm Bakımı & Havuz Drenajı (Node Drain)**: Sistem yöneticisi, **Hedefler** sayfasından veya `POST /api/targets/{id}/drain` çağrısıyla herhangi bir hedef düğümü bakım moduna ("Drenaj") alabilir. Drenaj durumundaki düğüm, mevcut açık bağlantıları kesintiye uğratmadan yeni trafik yönlendirme havuzundan çıkarılır. **Aktif et** butonuna tıklanarak veya `POST /api/targets/{id}/undrain` çağrısıyla düğüm sıfır kesintiyle yeniden yük dengeleme havuzuna alınır.

## Konteyner Registry'leri

Özel konteyner imajlarını çekerken (örneğin özel Docker Hub depoları, GitHub Packages `ghcr.io`, GitLab Registry, AWS ECR veya özel bir registry sunucusu), kimlik bilgilerini WebUI'daki **Registry'ler** sayfasından veya admin API üzerinden yapılandırın.

```json
{
  "server": "ghcr.io",
  "username": "octocat",
  "password": "ghp_xxxxxxxxxxxxxxxxxxxx"
}
```

- Registry parolaları ve kişisel erişim token'ları `r3v3rs3.key` ile mühürlenir ve yalnızca standart Docker `X-Registry-Auth` ile imaj çekme sırasında hedef konteyner motoruna iletilmek üzere açılır.
- Anahtar döndürme (`POST /api/platform/key/rotate`), depolanan tüm registry sırlarını tek bir atomik işlemde çözüp yeni anahtarla yeniden mühürler.
- Bir imaj uygulaması deploy edilirken, r3v3rs3 ilgili registry sunucusunu (örn. `ghcr.io` veya `docker.io` / `registry-1.docker.io`) tespit eder, eşleşen kimlik bilgilerini ekler ve çekme isteğini yerel motora veya uzak agent'lara iletir.

## WebUI

**Kontrol Paneli** (`/`), sistem durumunun, portların, proxy'lerin, uygulamaların, veritabanlarının, hedeflerin, disk depolama alanının ve mevcut güncellemelerin tek ekranda özetini sunar. Kenar çubuğundaki **Platform** grubu **Projeler**, **Uygulamalar**, **App Store**, **Veritabanları**, **Yedekler**, **Hedefler**, **Git Sağlayıcıları**, **Registry'ler** ve **Çevre Grupları** sayfalarını içerir. Grup yalnız platform açıkken görünür. **Git Sağlayıcıları** ve **Registry'ler** sayfaları Edit/Admin izni olan hesaba görünür. Orada bağlantı veya registry ekleme, değiştirme ve silme yalnız admin'e açıktır. Grup yalnız proxy listesi olmayan hesaplarda görünür. Read izni olan hesap uygulamaları, deployment'larını ve log'larını görür. Edit izni uygulama ekler, değiştirir, deploy eder ve siler.

### Kontrol Paneli

**Kontrol Paneli**, sistem operasyonlarını tek bir birleşik ekranda özetler:
- **Durum Kartları**: Portlar, proxy'ler, uygulamalar (güncelleme rozetleriyle), veritabanları ve agent hedefleri için canlı sayılar ve aktif oranları; doğrudan ilgili yönetim sayfasına bağlanır.
- **Disk Alanı**: Kullanılan ve kullanılabilir disk kapasitesini gigabayt ve yüzde olarak gösteren gerçek zamanlı depolama göstergesi.
- **Son Dağıtımlar**: Tüm uygulamalardaki en son deployment işleri; çalışma durumunu, tetikleyici kaynağını ve başlama zamanını görüntüler.
- **Hızlı Bağlantılar**: Proxy, port ve uygulama oluşturmak veya App Store kataloğunu keşfetmek için doğrudan kısayollar.
- **Admin API**: `GET /api/dashboard` uç noktası `DashboardSummary` nesnesini döndürür.

### Projeler

**Projeler** sayfası uygulamaları ve veritabanlarını yapılandırılmış projeler ve dağıtım ortamları altında organize eder:

- Projeler (örn. *E-Ticaret*) oluşturun ve isteğe bağlı olarak ilk ortam adlarını belirleyin (varsayılan: `production`).
- Her proje altında birden fazla yalıtılmış ortam yönetin (örn. `production`, `staging`, `preview`).
- Ortamdaki tüm uygulamaların otomatik olarak miras alacağı paylaşılan ortak ortam değişkenlerini ve şifrelenmiş gizli anahtarları yapılandırın.
- Belirli bir projeye veya ortama ait uygulamaları ve veritabanlarını filtrelemek ve görüntülemek için doğrudan hızlı bağlantılar.
- **Ortamlar Arası Karşılaştırma & Eşitleme**: Projeler tablosunda **Ortamlar** butonuna tıklandığında açılan pencerede her ortam için sekmelerin yanı sıra, interaktif yan yana diff tablosu, tek tıkla eksikleri eşitleme ve tekil anahtar kopyalama desteği sunan **Karşılaştır ve Eşitle** sekmesi yer alır.

### Uygulamalar

**Uygulamalar** sayfası her uygulamayı **Kaynak**, **Alan adları** ve **Son deployment** durumuyla listeler. Uygulama adına tıklamak doğrudan [Uygulama Panosu](#uygulama-panosu) ekranını açar. Bir uygulamanın satır işlemleri şunlardır:

- **Görüntüle** uygulamaya özel yönetim panosunu açar.
- **Düzenle** uygulama ayar formunu açar (`/apps/{id}/settings`).
- **Terminal** web terminalini açar.
- **Dosyalar** dosya yöneticisini açar.
- **Deployment'lar** deployment geçmişini açar.
- **Log** container log'unu açar.
- **Deploy et** onaydan sonra bir deployment başlatır.

Sayfa, bitmemiş bir deployment varken uygulamaları 2 saniyede bir, yoksa 10 saniyede bir yeniden okur.

### Uygulama Panosu

Uygulama listesinden bir uygulamaya tıklandığında `/apps/{id}` adresindeki özel yönetim panosu açılır. Pano şu bileşenleri bir araya getirir:

- **Üst Gezinti Sekmeleri**: **Genel Bakış**, **Dağıtımlar**, **Loglar**, **Terminal**, **Dosyalar** ve **Ayarlar** arasında hızlı geçiş.
- **Canlı Durum ve Telemetri**: Konteyner çalışma süresi (uptime), CPU kullanım yüzdesi, kota sınırına göre bellek kullanımı ve ağ bant genişliği (RX/TX).
- **Geçmiş Metrikler ve Trendler**: CPU %, bellek tüketimi, kümülatif ağ trafiği, istek sayıları ve kaynak doygunluk teşhislerini gösteren sparkline grafikleri.
- **Kaynak Teşhis Alarmları**: CPU CFS kota kısıtlaması (throttling) ve bellek OOMKill olayları için aksiyon önerileri içeren anlık uyarı kartı.
- **Aktif Dağıtım Kartı**: Çalışan commit hash'i, branch adı, commit mesajı, yazar, dağıtım süresi ve hedef node bilgisi.
- **Hızlı Aksiyonlar Barı**: Tek tıkla **Deploy**, **Yeniden Başlat** (Restart), önceki sürüme **Geri Al** (Rollback), **Terminal** ve **Loglar** butonları.
- **Compose Mimarisi ve Topoloji**: Compose çok servisli uygulamalar için görsel mimari bağlantı şeması ve konteyner yönetim tablosu.
- **Son Loglar Önizlemesi**: En son 15 log satırını gösteren terminal önizleme kutusu. Pano log için en fazla 5 saniye bekler. Container runtime zamanında yanıt vermezse önizleme nedeni gösterir (API yanıtında `logs_error`) ve panonun geri kalanı log olmadan yüklenir.
- **Okunamayan Bölümler**: Container runtime servisler, kaynak teşhisi veya log boyutu için yanıt vermezse pano o bölüm olmadan yüklenir ve bölümün adını bir uyarıda gösterir (API yanıtında `unavailable`; değerleri `services`, `diagnostics` ve `log_size`). Sebep sunucu log'una yazılır. Platform veritabanı okunamazsa isteğin tamamı hata yanıtı alır.
- **API, MCP ve CLI Eşitliği**: `GET /api/apps/{id}/dashboard`, MCP aracı `get_app_dashboard` ve CLI komutu `r3 app get-dashboard <APP_ID>` ile tam yönetim eşitliği.

### App Store

**App Store** sayfası tek tıkla kurulan uygulamaların kataloğunu listeler; ayrıntı için [App Store](#app-store) bölümüne bakın. **Kur**, girdinin alanları doldurulmuş app formunu açar; Compose girdisi ayrıca **Değişkenlerini** listeler, uygulamayı oluşturmak onları kaydeder ve ilk deployment'ı başlatır. **Kataloğu yenile** güncel kataloğu depodan hemen indirir.

### Uygulama ekleme ve değiştirme

**Ekle** boş bir uygulama formu açar. **Kaynak** alanında **Image**, **Git** veya **Compose** seçilir ve form o kaynağın alanlarını gösterir. Git veya Compose uygulaması reposunu bir **Git sağlayıcı bağlantısı** ile seçebilir, bkz. [Bağlantılı uygulamalar](#baglantili-uygulamalar). Compose uygulamasında **Volume'lar**, **Yeniden başlatma politikası**, **Bellek limiti (MB)** ve **CPU limiti** gizlenir, çünkü bunları Compose dosyası ayarlar.

- **Alan adları** alanına her satıra bir alan adı yazın. r3v3rs3 yapılandırılan alan adlarını gerçek zamanlı denetler ve **Otomatik Wildcard SSL Paylaşımı** uygular: sunucuda aktif bir wildcard sertifikası (`*.example.com` gibi) varsa, alt alan adları (`api.example.com`, `shop.example.com`) ek bir TLS ayarına veya yinelenen sertifika siparişine gerek kalmadan anında korunur. Harici özel alan adları eklendiğinde WebUI, genel ana bilgisayara yönlenen CNAME kurulum yönergeleri ve tek tıkla genel DNS kayıtlarını sorgulayan **CNAME Doğrula** butonunu sunar.
- **Volume'lar** alanına her satıra bir mount yazın: `volume:/yol`, salt okunur mount için `volume:/yol:ro`.
- **Bellek limiti (MB)** tam bir megabayt değeri, **CPU limiti** `1.5` gibi bir CPU sayısı alır. Boş alan limit koymaz.

**Oluştur** uygulamayı kaydeder ve sayfasını açar. Mevcut bir uygulamanın sayfasında formun altında şu bölümler bulunur:

- **Git token**, Git veya Compose uygulamasında. **Token'ı ayarla** bir token kaydeder, **Token'ı kaldır** onaydan sonra token'ı siler. Sayfa yalnız token'ın ayarlı olup olmadığını gösterir.
- **Webhook**. Bağlantısı olan uygulamada bu bölüm, webhook'un sağlayıcıda kurulu olup olmadığını veya neden kurulmadığını **Webhook'u yeniden kur** ile birlikte gösterir. **Secret oluştur** [webhook](#webhook-lar) secret'ını oluşturur ve onu sayfanın adresindeki hook adresi olan **Payload URL** ile birlikte bir kez gösterir. Sayfadan ayrılmadan önce ikisini de kopyalayın. **Yeni secret oluştur** onaydan sonra secret'ı değiştirir, **Webhook'u kapat** onaydan sonra secret'ı siler.
- **Ortam değişkenleri**. **Değişken ekle**, **Key**, **Değer** ve **Secret** kutusu olan bir satır ekler. Kaydedilmiş secret bir değişkenin değeri **Değişmedi** olarak görünür. Değeri korumak için alanı boş bırakın. **Değişkenleri kaydet** bütün değişkenleri değiştirir ve sonraki deployment bunları kullanır.
- **Uygulamayı sil** onaydan sonra uygulamayı container'larıyla birlikte siler.

### Metrikler

Uygulamanın sayfasında bir **Metrikler** kartı vardır. Uygulama çalıştığı sürece sunucu 30 saniyede bir bir örnek kaydeder: container'ın CPU'su, belleği, ağ arayüzlerinin baytları ve uygulamanın proxy'sinin karşıladığı istekler; her biri önceki örneğe göre değişim olarak. Kart en son değerleri, son saatlerin CPU ve istek grafiklerini ve son örneğin zamanını gösterir. Örnekleri 10 saniyede bir yeniden okur. Geçmiş bir gün boyunca platform veritabanında kalır; çalışmayan bir uygulama örnek kaydetmez. Agent target üzerindeki bir uygulamanın container istatistikleri alınmaz, yalnız istekleri kaydedilir. Bu sunucudaki bir container'ın istatistikleri okunamazsa o tur uygulama için örnek kaydedilmez ve sebep sunucu log'una yazılır. Sonraki örnek ağ trafiğini okunan son örneğe göre sayar.

### Deployment geçmişi

Deployment geçmişi son 100 deployment'ı durumu, **Tetikleyen** (**Elle**, **Webhook** veya **Geri alma**), **Commit**, **Hesap**, **Başlangıç**, **Süre** ve **Mesaj** ile gösterir. **Geri al** onaydan sonra önceki bir deployment'ı yeniden başlatır. Link yalnız bitmiş, artık çalışmayan ve image özeti kaydedilmiş bir deployment'ta görünür. Compose uygulamasında kaydedilmiş commit gerekir. Uygulamanın bitmemiş bir deployment'ı varken link gizlenir. Sayfa **Uygulamalar** sayfasıyla aynı aralıklarla yenilenir.

### Log

Log sayfası çalışan container'ın stdout ve stderr çıktısının son 200 satırını gösterir ve yeni satırları WebSocket bağlantısı üzerinden canlı aktarır. Üst araç çubuğu canlı akış geçişi (canlı veya duraklatıldı), otomatik kaydırma anahtarı, eşleşen satır sayısını gösteren gerçek zamanlı arama/filtreleme kutusu ve log çıktısını `.txt` dosyası olarak dışa aktaran **İndir** butonu sunar. Docker Compose uygulamalarında araç çubuğundaki **Servis** seçici menüsü sayesinde projedeki belirli bir servis konteynerinin stdout ve stderr çıktıları filtrelenebilir. Çalışan container'ı olmayan uygulamada "Uygulamanın çalışan container'ı yok." mesajı görünür.

### Terminal

Admin hesap, uygulama sayfasında bir **Terminal** linki, ayrıca Veritabanları sayfasında çalışan her veritabanının yanında doğrudan bir **CLI** butonu görür. Link, WebSocket bağlantısı üzerinden çalışan container içinde etkileşimli bir terminal açar; pencerenin boyut değişikliği container terminalinin boyutunu da değiştirir. Terminal arayüzü çoklu sekme desteği, komut geçmişi hafızası ve hızlı bakım snippet kontrolleri sunar:

- **Çoklu Oturum Sekmeleri (Multi-Tab Sessions)**: Aynı çalışan konteyner içinde birden fazla eşzamanlı terminal oturumu (sekme) açabilirsiniz. Her sekme kendi bağımsız WebSocket bağlantısını ve süreç yürütmesini korur. Aktif komutları, arka plan işlemlerini veya kaydırma geçmişini kaybetmeden sekmeler arasında anında geçiş yapabilirsiniz. Hızlı kabuk çipleriyle (`+ sh`, `+ bash`, `+ zsh` veya veritabanları için `+ psql` / `+ mysql` / `+ redis-cli` / `+ mongosh`) tek tıkla yeni sekmeler açabilirsiniz.
- **Komut Geçmişi Hafızası & Gezinme (Command History & Navigation)**: Çalıştırılan komutlar oturum hafızasında saklanır. Komut giriş kutusunda Yukarı (`↑`) ve Aşağı (`↓`) yön tuşlarıyla önceki komutlar arasında gezinebilirsiniz. **Geçmiş** butonuna tıklayarak gerçek zamanlı arama filtrelemeli bir komut geçmişi penceresi açabilir, geçmiş komutları tek tıkla aktif terminalde çalıştırabilir, komut kutusuna yerleştirebilir, panoya kopyalayabilir veya geçmişi temizleyebilirsiniz.
- **Hızlı Bakım Snippet Paneli (Maintenance Snippets)**: **Snippet'lar** panelini açarak **Sistem** (`ps aux`, `top -b -n 1`, `df -h`, `free -m`, `uptime`, `uname -a`), **Dosyalar** (`ls -lah`, `pwd`, `du -sh * | sort -h`, `find . -maxdepth 2 -type f`), **Ağ** (`ip addr`, `netstat -tuln`, `curl -I localhost`, `cat /etc/hosts`, `cat /etc/resolv.conf`), **Ortam** (`env | sort`, `whoami && id`) ve **Veritabanı** (PostgreSQL, MySQL, MariaDB, Redis ve MongoDB bakım komutları) kategorilerine ayrılmış hazır bakım komutlarına erişebilirsiniz. Herhangi bir snippet'a tıklayarak doğrudan aktif sekmede çalıştırabilir veya parametreleri düzenlemek için komut kutusuna yerleştirebilirsiniz.
- **Kabuk Seçimi & Geri Çekilme (Shell Selection & Fallback)**: `/bin/sh`, `/bin/bash`, `/bin/zsh` arasında tek tıkla geçiş yapabilir veya özel komut girebilirsiniz. Hedef konteynerde `bash` veya `zsh` gibi gelişmiş bir kabuk yüklü değilse (minimalist Alpine tabanlı kalıplar gibi), sistem oturumu koparmadan bilgilendirici bir uyarı yazdırır ve otomatik olarak `/bin/sh` kabuğuna geri döner.
- **Veritabanı CLI Kısayolları**: Yönetilen bir veritabanının terminaline girildiğinde ilk sekme otomatik olarak ilgili veritabanı motorunun CLI aracıyla (`psql`, `mysql`, `mariadb`, `redis-cli`, `mongosh`) başlar. Kimlik ve parola bilgileri otomatik uygulanır. Operatörler veritabanı konsolunu kapatmadan yan sekmede `sh` veya `bash` açarak dosya sistemini aynı anda inceleyebilir.
- **Oturum Aksiyonları**: **Çıktıyı Kopyala** butonu aktif terminal ekranındaki tüm metni panoya kopyalar; **Temizle** butonu ise ekran çıktısını sıfırlar.

Terminal, uygulama r3v3rs3 sunucusunun kendi Docker Engine'inde çalışırken kullanılabilir; agent hedefindeki bir uygulamanın henüz terminali yoktur. Bir hesabın açtığı her terminal audit log'una, seçilen kabuk veya CLI aracı bilgisiyle birlikte `open_app_terminal` olarak geçer.

### Dosyalar

Admin hesap, uygulama sayfasında bir **Dosyalar** linki de görür. Link, çalışan container'ın volume'lerindeki dosyaları açar. Sayfa bir volume seçer, dizinlerini listeler ve **Görüntüle** ile bir dizini açar. Bir dosya satırı **İndir**, **Düzenle** ve **Sil** sunar; **Düzenle** 1 MB'a kadar bir dosyayı metin olarak açar ve **Kaydet** geri yazar. Sayfanın üst barı geçerli dizine bir dosya yükler ve bir üst dizine çıkar. Her boyuttaki dosya yüklenebilir ve indirilebilir. Dosya, r3v3rs3 sunucusunun diskinden sınırlı parçalar hâlinde geçer. Bu yüzden sunucunun belleği dosyanın boyutuyla birlikte büyümez. Bu diskte 1 GiB'tan az boş alan bırakacak bir aktarım `507 Insufficient Storage` hatasıyla durur. Bu hatayla duran bir yükleme, volume'deki dosyayı değiştirmez. Yazma işlemleri read-only olmayan bir volume içinde kalır; sayfa read-only bir volume için yükleme, düzenleme ve silme butonlarını göstermez. Terminal gibi dosyalar da yalnız uygulama r3v3rs3 sunucusunun kendi Docker Engine'inde çalışırken kullanılabilir. Her yükleme audit log'una `upload_app_file`, her silme işlemi de `delete_app_file` olarak geçer.

#### Volume Yedekleri, Snapshot'lar ve Doğrudan Arşiv Dışa/İçe Aktarma

Dosyalar sayfası kalıcı volume'ler için kapsamlı yedekleme ve snapshot yönetimi sunar. Kısa ömürlü bir BusyBox yardımcı container'ı volume'ü bağlar ve `tar` çalıştırır. Bu yüzden her adım, shell veya `tar` içermeyen bir uygulama image'ında da çalışır. Arşiv, volume'ün boyutundan bağımsız olarak sınırlı parçalar hâlinde taşınır. Arşiv her dosyanın sahibini, iznini ve sembolik linklerini korur. Geri yükleme her dosyayı volume içindeki kendi yerine koyar. Eski bir sürümün aldığı ve ilk girdisi bağlama dizini olan snapshot da volume'ün içine geri yüklenir:

- **Snapshot Oluştur**: Çalışan container üzerinden volume'ün tam sıkıştırılmış `.tar.gz` snapshot'ını alır, yerel diskte saklar ve yedekleme ayarlarında S3 yapılandırılmışsa otomatik olarak harici S3 depolamasına yükler.
- **Snapshot'tan Geri Yükle**: Alınmış bir snapshot'ı tek tıkla doğrudan container volume'ünün içine açarak geri yükler.
- **Snapshot İndir**: Kayıtlı herhangi bir volume snapshot'ını `.tar.gz` formatında tarayıcıya indirir.
- **Arşivi Dışa Aktar (.tar.gz)**: Volume'ün canlı içeriğini ayrı bir snapshot dosyası oluşturmadan doğrudan `.tar.gz` akışı olarak indirir.
- **Arşiv İçe Aktar**: Yüklenen bir `.tar.gz` veya `.tar` arşivini doğrudan aktif volume içine çıkarır (extract eder). Her boyuttaki arşiv içe aktarılabilir. İçeriği açıldığında diskte 1 GiB'tan az boş alan bırakacak bir arşiv, volume'e ulaşmadan reddedilir.

Snapshot alma, geri yükleme, snapshot silme, dışa aktarma ve içe aktarma, uygulamayı bir deployment gibi kilitler. Uygulamanın başka bir işi (deployment, durdurma, silme veya zamanlanmış komut) çalışırken bu işlemler `409 app_busy` yanıtını alır. Bu işlemlerden biri sürerken başlayan bir deployment da aynı yanıtı alır. İçe aktarma uygulamayı yalnız arşivin tamamı yüklendikten sonra kilitler, snapshot alma ise S3'e yüklemeden önce kilidi bırakır. Başlayan bir işlem, onu başlatan istek kesilse de sonuna kadar çalışır.

### Zamanlanmış Komutlar

Her uygulama konsolunun üst gezinme çubuğunda, çalışan deployment container'ı içinde düzenli aralıklarla tek seferlik veya periyodik arka plan komutları çalıştırmak için özel bir **Komutlar** (`/apps/{id}/commands`) sekmesi yer alır (veritabanı bakımı, cache temizleme, ısınma görevleri vb.).

Her komut tanımı şunları içerir:
- **İsim**: Görevi tanımlayan açıklayıcı bir isim.
- **Zamanlama**: Zaman ifadesi. Günlük UTC saati `HH:MM` (ör. `03:00`), standart 5 alanlı cron sözdizimi (ör. `*/15 * * * *`, `0 2 * * *`), kısaltma makroları (`@hourly`, `@daily`) veya aralık ifadeleri (`@every 15m`, `@every 1h`, `@every 30s`; asgari aralık 10s'dir) desteklenir. Cron ifadesinde haftanın günü alanı pazarı hem `0` hem `7` olarak kabul eder. `*/2` gibi bir adım, alanın ilk değerinden sayılır: dakika ve saat 0'dan, ayın günü ve ay 1'den başlar (`0 0 */2 * *` ayın 1, 3, 5 ve sonraki tek günlerinde çalışır).
- **Komut**: Container içinde `sh -c` ile çalıştırılacak komut.
- **Etkin**: Arka plan zamanlayıcısının süresi gelen görevi otomatik olarak çalıştırıp çalıştırmayacağı.

Oluşturma ve güncelleme sırasında sunucu; komut adının ve komutun boş olmadığını, zamanlamanın ise geçerli biçimlerden biriyle tam eşleştiğini doğrular.

Sunucu, süresi gelen komutları kontrol edip çalıştırmak için her 30 saniyede bir arka plan döngüsü yürütür. Mevcut bir komut **Düzenle** modal'ı üzerinden güncellenebilir (`PUT /api/apps/{id}/commands/{cmd_id}`) veya **Şimdi çalıştır** butonu ile anında elle de çalıştırılabilir. Her satırda son çalıştırma durumu, çıkış kodu ve süresi kaydedilir; **Çıktı** butonu ise en son çalıştırmanın stdout ve stderr çıktısını gösteren bir modal açar. Bir komut en fazla 5 dakika çalışır. Süre dolunca r3v3rs3 komutun process'lerini container içinde sonlandırır ve çalıştırmayı başarısız olarak kaydeder. Sonraki çalıştırma ancak bundan sonra başlar. **Şimdi çalıştır** isteğini gönderen bağlantısını kapatsa da bu kural geçerlidir.

### Hedefler

**Hedefler** sayfası yerel hedefi ve agent hedeflerini **Tür**, **Durum** (**Bağlı**, **Bağlı değil** veya **Kayıt bekliyor**), **Son görülme** ve agent'ın **Sürüm** bilgisiyle listeler. Sayfa listeyi 10 saniyede bir yeniden okur. Uygulama formundaki **Hedef** seçimi her hedefin adının yanında durumunu gösterir.

Admin hesabı ayrıca şunları görür:

- Listenin altındaki **Ekle** butonu. **Agent hedefi ekle** formunu bir modal içinde açar. Form bir agent adı ve coğrafi yakınlık yönlendirmesi için isteğe bağlı bir **Bölge** kodu (ör. `eu`, `na`, `tr`, `apac`) kabul eder. **Ekle** hedefi oluşturur ve **Token** değerini, agent'ın `install.sh` komutu ve `docker run` komutuyla birlikte sayfanın üstünde bir kez gösterir. Sayfadan ayrılmadan önce bunları kopyalayın.
- Herhangi bir hedefin satırındaki (yerel veya agent) **Bölgeyi Düzenle** butonu. Düğümün coğrafi bölge kodunu atamak veya güncellemek (`PUT /api/targets/{id}/region`) ya da boş bırakarak bölge atamasını kaldırmak için bir modal açar.
- Bir agent hedefinin satırındaki **Yeni token**. Onaydan sonra yeni bir kayıt token'ı oluşturur.
- Bir agent hedefinin satırındaki **Sil**. Onaydan sonra hedefi siler.
- Bir bağlı agent hedefinin satırındaki **Güncelle**. En son sunucu ikili dosyasını agent'a iter ve agent'ı yeniden başlatır.
- Bağlı agent'lar varken listenin üstündeki **Tüm Agent'ları Güncelle** butonu. Eski sürümlü bağlı agent'ların tümüne güncellemeyi iter.

`agent_port` ayarlı değilse ekleme ve yeni token işlemleri `400 agent_port_missing` yanıtını alır.

### Disk Hijyeni ve Temizleme Politikası

**Hedefler** sayfası, kullanılmayan Docker kaynaklarını otomatik temizlemek ve disk tükenmesini önlemek için bir **Disk Hijyeni ve Temizleme Politikası** kartı sunar:

- **Kapsam**: Zamanlanmış temizlik ve **Şimdi Temizle**, r3v3rs3 sunucusunun Docker makinesini ve her agent hedefinin makinesini temizler. Agent makinesinde temizlik yalnız platformun sahip olduğu veya yeniden oluşturabildiği kaynakları siler: uygulama etiketi taşıyan durmuş container'lar, artık (dangling) imaj katmanları ve derleme önbelleği. Agent makinesindeki diğer container'lar, etiketli imajlar ve birimler kalır, çünkü bunlar platform dışındaki bir yazılıma ait olabilir. Temizlik hiçbir makinede durdurulmuş uygulamaların container'larını silmez. Deployment, veritabanı yedeği veya geri yükleme gibi bir işlemi süren uygulamaların container'larını da silmez, çünkü bu container'lar yeniden başlatılır. Böyle bir işlemden geriye kalan container'ı sonraki temizlik siler. Süren bir birim yedeğinin, geri yüklemenin, içe veya dışa aktarmanın yardımcı container'ı da kalır. **Konteyner günlükleri otomatik budama** açıksa, agent üzerindeki uygulamaların döndürülmüş log dosyaları agent makinesinde silinir. Önce sunucu makinesi temizlenir ve çalışma zamanı kaydedilir. Bu yüzden çevrimdışı bir agent temizliği kendi adıyla başarısız kılar, ama zamanlayıcının sunucu makinesini yeniden temizlemesine yol açmaz. Disk basıncına duyarlı temizlik her makineyi ayrı ölçer: sunucu makinesini ve her agent makinesinde Docker verisinin bulunduğu diski. Diski eşiğe ulaşan makine, 15 dakikada en fazla bir kez, yalnız kendi temizliğini alır. `system.disk_pressure` webhook'u bir agent makinesini `target` alanında adıyla bildirir. Yanıt vermeyen bir agent atlanır ve log'a yazılır. Platformun isteğe bağlı **Logları Temizle** butonu, agent hedefindeki her uygulamanın döndürülmüş log dosyalarını da agent makinesinde siler.

- **Otomatik Zamanlanmış Temizlik**: Etkinleştirildiğinde, arka plan işleyicisi kaynakları yapılandırılan zaman aralığına göre temizler. Aralık, saat veya gün olarak pozitif bir sayıdır (ör. `24h`, `7d` veya `7days`). Sunucunun okuyamadığı bir aralık kaydedilmez ve `invalid_prune_policy` hatası döner.
- **Disk Basıncına Duyarlı Acil Temizlik**: Zamanlanmış aralıklara ek olarak, düğüm disk kullanımı yapılandırılan yüzde eşiğine (10 ile 99 arası, varsayılan: %85) ulaştığında veya aştığında otomatik bir acil durum temizliği tetiklenir. 15 dakikalık bekleme süresi (cooldown) peş peşe gereksiz döngüleri engeller; tetiklenen her acil temizlik `system.disk_pressure` giden webhook bildirimini ateşler ve geri kazanılan alan ayrıntılarıyla denetim günlüğü kaydı oluşturur. Eşik boş bırakılarak reaktif temizlik devre dışı bırakılabilir.
- **Kaynak Seçimi**: Kullanılmayan ve artık (dangling) imajlar, durdurulmuş konteynerler, BuildKit derleme önbelleği ve referanssız birimler için ayrı kontrol anahtarları.
- **Derleme Önbelleği Saklama Limiti**: Temizleme politikası ayarlarında **Derleme önbelleği saklama limiti (MB)** (`build_cache_keep_storage_mb`), diskte sonraki derlemeler için tutulacak azami BuildKit önbellek miktarını megabayt cinsinden belirler. Belirtildiğinde, temizlik sırasında Docker Engine'e BuildKit'in `keep-storage` sınırı iletilir; böylece sık kullanılan katmanlar sonraki hızlı derlemeler için saklanırken eski ara katmanlar temizlenir. Alan boş bırakıldığında tüm referanssız derleme önbelleği silinir.
- **Uygulama Geri Alma İmajı Saklama**: **Uygulama başına saklanan derleme imajı sayısı** (`kept_builds_count`, varsayılan: 5) üzerinden yapılandırılır. İmaj temizliği ve dağıtım sonrası temizlik adımlarında r3v3rs3, tüm platform uygulamalarında mevcut imaj etiketlerini inceler ve her uygulama için belirtilen sayıda en yeni derleme imajını korur. Bu sayede kesintisiz geri alma (zero-downtime rollback) için gereken geçmiş imaj sürümlerinin yanlışlıkla silinmesi önlenir.
- **Yalnızca Artık Katman Filtresi**: **Yalnızca artık imaj katmanlarını temizle** (`dangling_layers_only`) seçeneğinin etkinleştirilmesi, Docker Engine'in yalnızca etiketsiz ara katman artıklarını (`<none>:<none>`) silmesini sağlar, etiketli tüm imajları korur.
- **Konteyner Log Döndürme ve Otomatik Temizleme (Vacuum)**: Yeni dağıtılan tüm Docker konteynerleri, logların ana makinede kontrolsüz büyümesini önlemek için otomatik olarak `json-file` log sınırlarıyla (`max-size: 50m`, `max-file: 3`) yapılandırılır. İki sınırı disk temizleme politikası belirler: **En büyük konteyner log dosyası** (`container_log_max_size`; isteğe bağlı `k`, `m` veya `g` birimi olan bir sayı) ve **Konteyner başına saklanan log dosyası** (`container_log_max_file`). Yeni değer, image ve Git uygulamalarının sonraki deployment'larında oluşan konteynerlere uygulanır. Çalışan bir konteyner, uygulaması yeniden deploy edilene kadar eski sınırlarını korur. Compose uygulaması log ayarlarını kendi Compose dosyasından alır. Docker'ın okuyamadığı bir değer `invalid_prune_policy` hatasıyla reddedilir. Disk temizleme politikasında, **Konteyner günlükleri otomatik budama** (`prune_logs`) seçeneği ve megabayt cinsinden isteğe bağlı bir eşik değeri (varsayılan: 50 MB) etkinleştirilebilir. Zamanlanmış veya reaktif temizlik çalıştığında, logları eşiği aşan konteynerlerin döndürülmüş (`.1`, `.2`) log dosyaları konteynerler yeniden başlatılmadan silinir. Aktif log dosyası korunur: Docker Engine bu dosyanın boyutunu bellekte tutar. Dışarıdan boşaltılan bir dosya, container yeniden başlayana kadar `docker logs --tail` çağrısını ve **Loglar** sayfasını durdurur. Aktif dosyayı `max-size` sınırlar. Docker onu döndürür, döndürülen dosyayı bir sonraki temizlik siler. Docker'ın log dosyaları `root` kullanıcısına aittir; bu yüzden `install.sh`'in yazdığı sunucu unit'i `r3-server`'a `CAP_DAC_READ_SEARCH` ve `CAP_DAC_OVERRIDE` yetkilerini ve `<DockerRootDir>/containers` dizinine yazma izni verir. Agent hedefindeki bir uygulamanın log dosyalarını agent kendi makinesinde okur ve siler. Okunamayan veya silinemeyen bir log ya da başarısız bir prune adımı 0 boyut yerine hatasını bildirir.
- **İsteğe Bağlı Log Temizleme**: Herhangi bir uygulamanın **Log** sayfasında, ilgili uygulamanın konteynerlerinin döndürülmüş log dosyalarını silerek anında disk alanı kazanmak için bir **Günlükleri Buda** butonu (`POST /api/apps/{id}/logs/vacuum`) yer alır. Ayrıca **Hedefler** sayfasındaki **Disk Hijyeni ve Temizleme Politikası** kartında bulunan isteğe bağlı **Logları Temizle** butonu (`POST /api/platform/logs/vacuum`) tüm platformdaki döndürülmüş konteyner log dosyalarını tek hamlede siler.
- **Şimdi Temizle**: Anında temizlik başlatmak ve geri kazanılan alan ile silinen öğe sayılarını canlı görmek için **Şimdi Temizle** butonuna tıklayın (veya `POST /api/platform/prune/run` gönderin).
- **Çalıştırma İstatistikleri**: Son zamanlanmış temizleme, son acil durum disk basıncı temizleme zamanını ve geri kazanılan disk alanını gösterir.
- **CLI ve MCP Yönetimi**: Disk hijyeni ve temizleme politikaları hem CLI hem MCP üzerinden yönetilebilir. Etkin politikayı görüntülemek için `r3 platform get-prune-policy`, saklama ve temizleme parametrelerini güncellemek için `r3 platform update-prune-policy --enable true --keep-cache-mb 5120 --kept-builds 5 --dangling-layers-only true`, yeni konteynerlerin log sınırlarını değiştirmek için `r3 platform update-prune-policy --log-max-size 20m --log-max-file 5`, temizliği derhal çalıştırmak için `r3 platform run-prune` komutları kullanılır. MCP tarafında ise `get_prune_policy`, `update_prune_policy` ve `run_prune` araçları kullanılır.

### Düğüm Eşik Alarmları

**Hedefler** sayfası, ana makine kaynaklarını sürekli izlemek ve kritik eşiklere ulaşıldığında giden webhook bildirimleri göndermek için bir **Düğüm Eşik Alarm Kuralları** kartı sunar:

- **Düşük Boş Disk Alanı Uyarısı (`system.disk_low`)**: Kullanılabilir düğüm disk alanı yapılandırılan yüzde eşiğine (varsayılan: %10) veya altına düştüğünde alarm tetikler. Bildirim yükü toplam, kullanılabilir ve kullanılan disk baytlarını, geçerli boş yüzdeyi ve tetikleme eşiğini içerir.
- **Bant Genişliği Sıçrama Algılama (`system.bandwidth_spike`)**: Toplam düğüm ağ çıkış hızını saniye başına bayt cinsinden yapılandırılan eşikle karşılaştırarak ani trafik artışlarını algılar (WebUI'da MB/s cinsinden yapılandırılır). Linux üzerinde `/proc/net/dev` sayaçları, yedek olarak da konteyner ağ hızları üzerinden ölçülür.
- **Dosya Tanımlayıcı Tükenme Uyarısı (`system.fd_exhaustion`)**: `/proc/self/fd` üzerinden açık dosya tanımlayıcılarını işlem üst sınırı (`rlimit` NOFILE) ile karşılaştırır. Kullanım oranı yapılandırılan eşiğe (varsayılan: %80) ulaştığında veya aştığında acil durum webhook uyarısı fırlatır.
- **Soket / TIME_WAIT Tükenme Uyarısı (`system.socket_exhaustion`)**: `/proc/net/sockstat` üzerinden soket durumunu okur ve TCP `TIME_WAIT` soket sayısı yapılandırılan üst sınırı (örn. 10.000) aştığında uyarı fırlatarak yerel port tükenmesini (ephemeral port exhaustion) erkenden haber verir.
- **Spam Önleme Bekleme Süresi (Cooldown)**: Dahili 15 dakikalık bekleme süresi, uzun süreli yüksek trafik veya sürekli düşük disk durumlarında bildirim bombardımanını engeller.
- **Giden Webhook'lar ve Denetim Kayıtları**: Abone olunan giden webhook'lar bildirimleri `Sistem` kategorisi altında alır ve kural değişiklikleri denetim günlüğünde kayıt altına alınır.
- **CLI & MCP Eşitliği**: `r3 platform get-node-alerts` ve `r3 platform update-node-alerts` CLI alt komutları ile `get_node_alerts` ve `update_node_alerts` MCP araçları üzerinden %100 yönetilebilir.

### Webhook'lar

Yönetim altındaki **Webhook'lar** sayfası, giden olay bildirim hedeflerini yönetmek için merkezi bir kontrol paneli sunar:

- **Webhook Listesi**: Yapılandırılan tüm webhook'ları hedef URL, atanan isim, aktif/pasif rozeti, mühürlü anahtar durumu rozeti ve abone olunan olay etiketleriyle birlikte listeler.
- **Webhook Ekleme / Düzenleme Modalı**:
  - **İsim ve URL**: Hedef webhook uç noktası (örn. `https://hooks.slack.com/...`).
  - **Özel Başlıklar**: İsteğe bağlı özel HTTP başlıkları JSON nesnesi (örn. `{"Authorization": "Bearer ...", "X-Custom-Token": "..."}`).
  - **İmzalama Anahtarı**: HMAC-SHA256 yük imzalama için paylaşılan gizli anahtar.
  - **Aktif/Pasif**: Hedefi silmeden bildirim gönderimini geçici olarak durdurma veya açma.
  - **Kategorize Edilmiş Olay Seçimi**: Dört kategori altında gruplanmış onay kutuları (Deployment'lar, Veritabanları & Yedekler, Güvenlik & Sertifikalar, Sistem & Düğümler) ve tek tıkla **Tümünü Seç** / **Seçimi Temizle** düğmeleri.
- **Webhook Testi**: Yapılandırmayı kaydetmeden önce bağlantıyı ve imza doğrulamasını doğrulamak için hedef uç noktaya anında bir `test.ping` yükü gönderme.

### Yedekler

**Yedekler** sayfası (`/backups`), tüm platformdaki veritabanı ve volume yedeklerini, otomatik zamanlamaları, olağanüstü durum kurtarmayı (disaster recovery) ve yapılandırma yönetimini üç birleşik sekme altında tek bir noktadan yönetir:

#### 1. Veritabanı Yedekleri
- **Durum Kartları**: Toplam alınan yedek sayısı, tüketilen birikimli disk alanı, en son alınan yedeğin zaman damgası, yapılandırılan cron takvimi, Dead Man's Snitch / Heartbeat izleme durumu ve uzak S3 eşitleme durumunu gösteren gerçek zamanlı göstergeler.
- **Birleşik Yedekler Tablosu**: Tüm veritabanı motorlarındaki (PostgreSQL, MySQL, MariaDB, MongoDB, Redis) yedekleri motor etiketleri, veritabanı adı, yedek kimliği, boyutu, oluşturulma tarihi ve otomatik geri yükleme doğrulama durum rozeti ile listeler.
- **Arama ve Motor Filtreleri**: Veritabanı adı veya yedek kimliğine göre anında arama, ayrıca motor seçimine göre filtreleme.
- **Eylem Düğmeleri**:
  - **İndir**: Sıkıştırılmış `.dump.gz` dosyasını doğrudan indirme.
  - **Doğrula / Tatbikat**: Canlı veritabanını değiştirmeden yedeğin açılabilirliğini, sihirli baytları, şema bütünlüğünü ve keşfedilen tablo sayısını test eden etkileşimli tatbikat raporu.
  - **Geri Yükle**: Onay sonrasında aktif veritabanı verisinin yerine seçilen yedeği canlı container'a yazma.
  - **Sil**: Yerel yedek dosyasını ve manifest verisini silme.
- **Şimdi Yedek Al Modalı**: Sistemde yapılandırılmış herhangi bir veritabanını açılır listeden seçerek anında yedekleme tetikleme.
- **S3 Yedekleri Çekmecesi**: Uzak S3 uyumlu bulut depolamada saklanan veritabanı snapshot'larını inceleme ve geri yükleme. **S3'ten Geri Yükle** butonu iki hedefli bir pencere açar. **Yeni Veritabanı Olarak Geri Yükle** bir ad ve bir motor ister, yedeği yeni veritabanının ilk deployment'ı sırasında yükler. **Mevcut Veritabanına Geri Yükle** bir veritabanı seçtirir ve onayınızdan sonra verisinin üzerine yazar.
- **Ayarlar Modalı**: Otomatik UTC günlük yedekleme saatini, saklanacak yedek limitini, uzak depolama hedeflerini (S3, SFTP, rsync), periyodik geri yükleme testini ve Dead Man's Snitch / Heartbeat ping URL'sini yapılandırma.

#### 2. Platform Felaket Kurtarma (.r3bundle)
- **Şifreli Platform Yedekleri**: `r3v3rs3.db` veritabanı, ana şifreleme anahtarları (`r3v3rs3.key` ve varsa önceki anahtar ile bitmemiş bir yenilemenin anahtarı), küme mühür anahtarları, TLS sertifikaları, hesaplar ve uygulama tanımlarını içeren tek paketli, AES-256-GCM ile şifrelenmiş `.r3bundle` snapshot'ları oluşturma.
- **Uzak S3 Replikasyonu**: Yedek ayarlarında yapılandırılan uzak S3 bulut depolamasına felaket kurtarma paketlerini otomatik olarak yükleme.
- **S3'teki Kopyalar**: S3 bucket'ındaki paketleri listeleme, indirme, geri yükleme veya silme. Bu işlemler, paketi oluşturan sunucu kaybolduktan sonra da çalışır. Yerel snapshot'ı silmek S3 kopyasını silmez.
- **İsteğe Bağlı Yerel Yedekler**: Sunucudaki veritabanı ve volume yedekleri pakete girmez, bu yüzden sunucunun diskiyle birlikte kaybolur. Bunları eklemek için **Bu sunucudaki veritabanı ve volume yedeklerini de ekle** seçeneğini işaretleyin ya da uzak bir yedek hedefi yapılandırın. Ayrıntılar için [Yapılandırma ve veri depolama](@/reference/storage.tr.md) sayfasına bakın.
- **Snapshot Yönetim Tablosu**: Snapshot ID'si, zaman damgası, boyutu, arşivlenen dosya sayısı ve S3 yükleme rozetini inceleme; standart eylem simgeleriyle indirme, geri yükleme veya silme işlemlerini yürütme.
- **Yükle ve Geri Yükle**: Bir `.r3bundle` paket dosyasını yükleyip zorunlu parolasıyla tüm platform durumunu tek adımda geri yükleme. Her geri yüklemeden sonra sunucu, geri yüklenen durumu kullanmak için kendini yeniden başlatır.

#### 3. Yapılandırma Yedeği
- **JSON Yapılandırma İndirme**: Bütün ters proxy ve yönlendirme yapılandırmasını hassas anahtarlar maskelenmiş ve hesaplar hariç tutulmuş biçimde tek bir JSON dosyası olarak dışa aktarma.
- **Yapılandırma Geri Yükleme**: JSON yapılandırma dosyasını yükleyip onay iletişim kutusuyla anında kesintisiz geri yükleme.

## Yönetim API'si

| Route                                                          | İzin  | Açıklama                                                                                                                                                                                                                                            |
|----------------------------------------------------------------|-------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `GET /api/backups`                                             | Read  | Tüm veritabanlarındaki yedekleri motor ve meta verileriyle listeler.                                                                                                                                                                                |
| `GET /api/backups/overview`                                    | Read  | Tüm veritabanları genelinde özet istatistikler, zamanlama, saklama ve heartbeat izleme durumu.                                                                                                                                                      |
| `POST /api/backups/run`                                        | Edit  | Belirtilen bir veritabanının anında yedeğini alır.                                                                                                                                                                                                  |
| `GET /api/targets`                                             | Read  | Uygulamaları çalıştıran Docker host'ları ve agent'larının durumu.                                                                                                                                                                                   |
| `POST /api/targets`                                            | Admin | Bir agent hedefi ekler ve kayıt token'ını bir kez döndürür.                                                                                                                                                                                         |
| `POST /api/targets/upgrade`                                    | Admin | Bağlı tüm eski sürümlü agent hedeflerine en güncel ikili dosyayı iter.                                                                                                                                                                              |
| `POST /api/targets/{id}/token`                                 | Admin | Bir agent hedefinin yeni kayıt token'ını döndürür.                                                                                                                                                                                                  |
| `POST /api/targets/{id}/upgrade`                               | Admin | Belirtilen agent hedefine en güncel ikili dosyayı iterek hedefin agent'ını günceller.                                                                                                                                                               |
| `POST /api/targets/{id}/drain`                                 | Admin | Bir hedefi bakım moduna alır, konteynerlerini aktif yönlendirmeden çıkarır.                                                                                                                                                                         |
| `POST /api/targets/{id}/undrain`                               | Admin | Drenajdaki bir hedefi tekrar aktif yönlendirme havuzuna alır.                                                                                                                                                                                       |
| `DELETE /api/targets/{id}`                                     | Admin | Uygulaması olmayan bir agent hedefini siler ve agent'ının bağlantısını keser.                                                                                                                                                                       |
| `GET /api/registries`                                          | Read  | İmaj çekme için yapılandırılmış konteyner registry'leri.                                                                                                                                                                                            |
| `POST /api/registries`                                         | Admin | Konteyner registry kimlik bilgisi ekler.                                                                                                                                                                                                            |
| `PUT /api/registries/{id}`                                     | Admin | Konteyner registry kimlik bilgilerini günceller.                                                                                                                                                                                                    |
| `DELETE /api/registries/{id}`                                  | Admin | Konteyner registry kimlik bilgilerini siler.                                                                                                                                                                                                        |
| `GET /api/projects`                                            | Read  | Tüm projeleri ortamlarıyla birlikte listeler.                                                                                                                                                                                                       |
| `POST /api/projects`                                           | Edit  | İsteğe bağlı varsayılan ortamlarla yeni bir proje oluşturur.                                                                                                                                                                                        |
| `GET /api/projects/{id}`                                       | Read  | Ortamları ve uygulama sayısıyla proje ayrıntılarını döndürür.                                                                                                                                                                                       |
| `PUT /api/projects/{id}`                                       | Edit  | Proje adını ve açıklamasını günceller.                                                                                                                                                                                                              |
| `DELETE /api/projects/{id}`                                    | Edit  | Bir projeyi siler.                                                                                                                                                                                                                                  |
| `GET /api/projects/{id}/environments`                          | Read  | Bir projenin ortamlarını listeler.                                                                                                                                                                                                                  |
| `POST /api/projects/{id}/environments`                         | Edit  | Bir projeye yeni bir ortam ekler.                                                                                                                                                                                                                   |
| `GET /api/projects/{id}/environments/{env_id}`                 | Read  | Ortam ayrıntılarını döndürür.                                                                                                                                                                                                                       |
| `PUT /api/projects/{id}/environments/{env_id}`                 | Edit  | Ortam adını ve açıklamasını günceller.                                                                                                                                                                                                              |
| `DELETE /api/projects/{id}/environments/{env_id}`              | Edit  | Bir ortamı siler.                                                                                                                                                                                                                                   |
| `GET /api/projects/{id}/environments/{env_id}/env`             | Edit  | Secret değerleri olmadan paylaşılan ortam değişkenlerini döndürür.                                                                                                                                                                                  |
| `PUT /api/projects/{id}/environments/{env_id}/env`             | Edit  | Bir ortam için paylaşılan ortak ortam değişkenlerini değiştirir.                                                                                                                                                                                    |
| `GET /api/apps`                                                | Read  | Veritabanı sunucuları hariç uygulamalar. Onları `GET /api/databases` listeler.                                                                                                                                                                      |
| `POST /api/apps`                                               | Edit  | Uygulama ekler.                                                                                                                                                                                                                                     |
| `GET /api/apps/{id}`                                           | Read  | Bir uygulamayı döndürür.                                                                                                                                                                                                                            |
| `PUT /api/apps/{id}`                                           | Edit  | Bir uygulamayı değiştirir.                                                                                                                                                                                                                          |
| `DELETE /api/apps/{id}`                                        | Edit  | Bir uygulamayı container'larıyla birlikte siler.                                                                                                                                                                                                    |
| `GET /api/apps/{id}/env`                                       | Edit  | Secret değerleri olmadan ortam değişkenleri.                                                                                                                                                                                                        |
| `PUT /api/apps/{id}/env`                                       | Edit  | Ortam değişkenlerini değiştirir.                                                                                                                                                                                                                    |
| `POST /api/apps/{id}/env/generate`                             | Edit  | Eksik veya yer tutucu ortam değişkenleri için kriptografik güvenli secret değerleri üretir.                                                                                                                                                         |
| `POST /api/compose/env/generate`                               | Edit  | Ortam değişkeni şablonunu (.env metni veya girdiler) çözümler ve secret değerleri üretir.                                                                                                                                                           |
| `PUT /api/apps/{id}/git_token`                                 | Edit  | Private bir reponun token'ını ayarlar.                                                                                                                                                                                                              |
| `DELETE /api/apps/{id}/git_token`                              | Edit  | Token'ı siler.                                                                                                                                                                                                                                      |
| `POST /api/apps/{id}/webhook_secret`                           | Edit  | Yeni bir webhook secret'ı oluşturur ve onu bir kez döndürür.                                                                                                                                                                                        |
| `DELETE /api/apps/{id}/webhook_secret`                         | Edit  | Webhook'u kapatır.                                                                                                                                                                                                                                  |
| `POST /api/apps/{id}/hook`                                     | Edit  | Bağlantısı olan bir uygulamanın webhook'unu yeniden kurar.                                                                                                                                                                                          |
| `POST /hooks/apps/{id}`                                        | İmza  | İmzalı bir push ile uygulamayı deploy eder. Bkz. [Webhook'lar](#webhook-lar).                                                                                                                                                                       |
| `GET /api/apps/{id}/deployments`                               | Read  | Bir uygulamanın son 100 deployment'ı.                                                                                                                                                                                                               |
| `GET /api/apps/{id}/logs?tail=200`                             | Read  | Çalışan deployment'ın container log'unun son satırları, 1 ile 1000 satır arası. Uygulamanın çalışan deployment'ı yoksa `running` değeri `false` olur.                                                                                               |
| `GET /api/apps/{id}/logs/live?tail=200`                        | Read  | Bağlantıyı çalışan container'ın log'unun canlı WebSocket akışına çevirir.                                                                                                                                                                           |
| `GET /api/apps/{id}/logs/size`                                 | Read  | Bir uygulamanın aktif ve döndürülmüş konteyner log boyutlarını döndürür.                                                                                                                                                                            |
| `POST /api/apps/{id}/logs/vacuum`                              | Edit  | Bir uygulamanın aktif konteyner loglarını keser ve döndürülmüş log dosyalarını siler.                                                                                                                                                               |
| `POST /api/apps/{id}/deploy`                                   | Edit  | Bir deployment başlatır.                                                                                                                                                                                                                            |
| `GET /api/apps/{id}/terminal?shell=`                           | Admin | Bağlantıyı çalışan container'ın WebSocket terminaline çevirir (isteğe bağlı kabuk veya DB CLI aracı seçimiyle).                                                                                                                                     |
| `GET /api/apps/{id}/files?path=`                               | Admin | Çalışan container'ın bir volume'ündeki dizinin girdilerini döndürür.                                                                                                                                                                                |
| `GET /api/apps/{id}/files/download?path=`                      | Admin | Bir volume içindeki dosyanın içeriğini döndürür.                                                                                                                                                                                                    |
| `PUT /api/apps/{id}/files?path=`                               | Admin | İstek gövdesini yazılabilir bir volume içindeki dosyaya yazar.                                                                                                                                                                                      |
| `DELETE /api/apps/{id}/files?path=`                            | Admin | Yazılabilir bir volume içindeki dosyayı veya dizini siler.                                                                                                                                                                                          |
| `GET /api/apps/{id}/commands`                                  | Read  | Bir uygulamanın zamanlanmış komutlarını listeler.                                                                                                                                                                                                   |
| `POST /api/apps/{id}/commands`                                 | Edit  | Uygulamaya yeni bir zamanlanmış komut ekler.                                                                                                                                                                                                        |
| `PUT /api/apps/{id}/commands/{cmd_id}`                         | Edit  | Mevcut bir zamanlanmış komutu günceller.                                                                                                                                                                                                            |
| `DELETE /api/apps/{id}/commands/{cmd_id}`                      | Edit  | Bir zamanlanmış komutu siler.                                                                                                                                                                                                                       |
| `POST /api/apps/{id}/commands/{cmd_id}/run`                    | Edit  | Zamanlanmış bir komutu container içinde derhal çalıştırır ve çıktısını döner.                                                                                                                                                                       |
| `GET /api/databases`                                           | Read  | Veritabanı uygulamaları; motor, port ve bağlantılarıyla.                                                                                                                                                                                            |
| `GET /api/databases/engines`                                   | Read  | Panelin sunduğu motorlar ve sürümler.                                                                                                                                                                                                               |
| `POST /api/databases/engines/refresh`                          | Edit  | Engine kataloğunu r3v3rs3-apps deposundan indirir.                                                                                                                                                                                                  |
| `POST /api/databases`                                          | Edit  | Bir veritabanı oluşturur, deployment'ını başlatır ve parolasını bir kez döndürür.                                                                                                                                                                   |
| `POST /api/databases/{id}/clone`                               | Edit  | Mevcut bir veritabanını klonlar. Klonun deployment'ı verileri geri yükler.                                                                                                                                                                          |
| `DELETE /api/databases/{id}`                                   | Edit  | Veritabanı app'ini siler. Volume'ü kalır.                                                                                                                                                                                                           |
| `GET /api/databases/{id}/credentials`                          | Admin | Root hesabını ve her tenant'ı parolası ve bağlantı dizesiyle döndürür. Okuma audit log'a yazılır.                                                                                                                                                   |
| `GET /api/databases/{id}/tenants`                              | Read  | Ortak bir sunucunun tenant'larını ve her birine bağlanan uygulamaları döndürür.                                                                                                                                                                     |
| `POST /api/databases/{id}/password`                            | Admin | Root hesabına (`{"tenant": null}`) veya bir tenant'a yeni parola verir, onu kullanan uygulamaları yeniden deploy eder ve parolayı bir kez döndürür.                                                                                                 |
| `DELETE /api/databases/{id}/tenants/{tenant}`                  | Admin | Hiçbir uygulamanın kullanmadığı bir tenant'ı kullanıcısı ve verisiyle siler.                                                                                                                                                                        |
| `GET /api/deployments/{id}`                                    | Read  | Bir deployment'ı döndürür.                                                                                                                                                                                                                          |
| `POST /api/deployments/{id}/rollback`                          | Edit  | Önceki bir deployment'ı tekrarlar.                                                                                                                                                                                                                  |
| `POST /api/deployments/{id}/approve`                           | Edit  | Bekleyen bir dağıtımı onaylar ve başlatır.                                                                                                                                                                                                          |
| `POST /api/deployments/{id}/reject`                            | Edit  | Bekleyen bir dağıtımı reddeder.                                                                                                                                                                                                                     |
| `GET /api/git/connections`                                     | Edit  | Secret'lar ve token'lar olmadan Git sağlayıcı bağlantıları.                                                                                                                                                                                         |
| `POST /api/git/connections`                                    | Admin | GitLab veya Gitea bağlantısı ekler.                                                                                                                                                                                                                 |
| `GET /api/git/connections/{id}`                                | Edit  | Bir bağlantıyı döndürür.                                                                                                                                                                                                                            |
| `PUT /api/git/connections/{id}`                                | Admin | Bir bağlantıyı değiştirir. `client_secret` yoksa mevcut secret kalır. GitHub App bağlantısında yalnız ad değişir.                                                                                                                                   |
| `DELETE /api/git/connections/{id}`                             | Admin | Hiçbir uygulamanın kullanmadığı bir bağlantıyı siler.                                                                                                                                                                                               |
| `POST /api/git/connections/{id}/authorize`                     | Admin | `{"redirect_uri": "<callback adresi>"}` gövdesiyle bir yetkilendirme başlatır ve sağlayıcının sayfasını, GitHub App'te ise kurulum sayfasını döndürür.                                                                                              |
| `POST /api/git/connections/{id}/installation`                  | Admin | GitHub App'in kurulumunu GitHub'dan okur ve bağlantıyı bağlar.                                                                                                                                                                                      |
| `POST /api/git/github_apps`                                    | Admin | `{"name": "...", "url": "...", "organization": "...", "redirect_uri": "<callback adresi>"}` gövdesiyle bir GitHub App başlatır. `url` ve `organization` isteğe bağlıdır. Yanıt, tarayıcının GitHub'a gönderdiği form adresini ve manifest'i içerir. |
| `GET /api/git/connections/{id}/repositories?search=&page=`     | Edit  | Bağlı hesabın veya kurulumun en fazla 50 repository'si.                                                                                                                                                                                             |
| `GET /api/git/connections/{id}/branches?repository=owner/name` | Edit  | Bir reponun en fazla 50 branch'i.                                                                                                                                                                                                                   |
| `GET /api/platform/prune`                                      | Read  | Disk temizleme politikasını ve hijyen ayarlarını döndürür.                                                                                                                                                                                          |
| `PUT /api/platform/prune`                                      | Admin | Disk temizleme politikasını günceller.                                                                                                                                                                                                              |
| `POST /api/platform/prune/run`                                 | Admin | Disk hijyeni temizliğini derhal çalıştırır ve geri kazanılan alanı döndürür.                                                                                                                                                                        |
| `POST /api/platform/logs/vacuum`                               | Admin | Sistemdeki tüm uygulamaların belirlenen eşiği aşan konteyner loglarını keser ve döndürülmüş log dosyalarını siler.                                                                                                                                  |
| `GET /api/webhooks`                                            | Read  | Yapılandırılmış tüm giden webhook'ları listeler.                                                                                                                                                                                                    |
| `POST /api/webhooks`                                           | Admin | Yeni bir giden webhook oluşturur.                                                                                                                                                                                                                   |
| `GET /api/webhooks/{id}`                                       | Read  | Bir giden webhook'un ayrıntılarını döndürür.                                                                                                                                                                                                        |
| `PUT /api/webhooks/{id}`                                       | Admin | Bir giden webhook yapılandırmasını veya anahtarını günceller.                                                                                                                                                                                       |
| `DELETE /api/webhooks/{id}`                                    | Admin | Bir giden webhook'u siler.                                                                                                                                                                                                                          |
| `POST /api/webhooks/test`                                      | Admin | Hedef URL'ye anında test ping yükü gönderir.                                                                                                                                                                                                        |
| `GET /oauth/git/callback`                                      | State | Sağlayıcının ve yeni bir GitHub App'in callback'i. Bkz. [Bağlanma](#baglanma) ve [GitHub App oluşturma](#github-app-olusturma).                                                                                                                     |

Proxy listesi olan hesap, her platform route'u için `403 forbidden` alır. Bkz. [Hesaplar](@/reference/accounts.tr.md). `[platform] enabled` kapalıyken her platform route'u `503 platform_disabled`, platform veritabanını veya key'ini açamadığında `503 platform_failed` yanıtını verir. Başka bir uygulamanın, hedefin veya bağlantının kullandığı ad `409 app_name_exists`, `409 target_name_exists` veya `409 git_connection_name_exists` alır. Bağlı olmayan bağlantı `409 git_connection_not_connected` alır. GitHub App kurulmadan `POST /api/git/connections/{id}/installation` isteği `409 github_app_not_installed`, sağlayıcıya giden başarısız istek `502 git_provider_failed` alır. Denetim kaydı, uygulamanın her değişikliğini, her deployment'ı, her geri almayı, deploy eden her webhook isteğini, hedefin her değişikliğini, her agent kaydını, Git sağlayıcı bağlantısının her değişikliğini ve yetkilendirmesini ve bir hesabın başlattığı her webhook kurulumunu kaydeder. Ortam değişkeni değişikliğinin özeti key'leri adlandırır, hiçbir değeri içermez. Token veya secret değişikliğinin özeti yalnız uygulamayı veya hedefi adlandırır. Webhook isteğinin özeti uygulamayı, sağlayıcıyı ve deployment'ı adlandırır. Agent kaydının özeti hedefi ve agent'ın sürümünü adlandırır. Bağlantının özeti bağlantıyı ve sağlayıcısını adlandırır, client secret'ı veya bir token'ı hiçbir zaman içermez. Yetkilendirmenin özeti hesabı da adlandırır. Webhook kurulumunun özeti uygulamayı adlandırır.
