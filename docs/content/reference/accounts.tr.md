+++
title = "Hesaplar"
aliases = ["/tr/accounts/"]
description = "Panel hesaplarının rolleri ve proxy listeleri"
weight = 7
+++

# Hesaplar

Her panel hesabının bir rolü vardır. Editör ve izleyici hesaplarının bir proxy listesi de olabilir. Yönetim paneli, yönetim API'si ve proxy'lerin [Panel Oturumu](@/reference/proxies.tr.md#panel-oturumu) kimlik doğrulaması aynı hesapları kullanır.

## Roller

| İşlem                                                                                                                                                                                                          | Admin           | Editör          | Proxy listesi olan editör          | İzleyici                                    |
|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------|-----------------|------------------------------------|---------------------------------------------|
| Proxy'leri okuma                                                                                                                                                                                               | bütün proxy'ler | bütün proxy'ler | listesindeki proxy'ler             | bütün proxy'ler veya listesindeki proxy'ler |
| Proxy ekleme                                                                                                                                                                                                   | evet            | evet            | evet, yeni proxy listesine eklenir | hayır                                       |
| Proxy'yi değiştirme, silme, cache'ini temizleme                                                                                                                                                                | evet            | evet            | listesindeki proxy'ler             | hayır                                       |
| Portları, sertifikaları, ACME kayıtlarını ve erişim listelerini okuma                                                                                                                                          | evet            | evet            | evet                               | evet                                        |
| Portları, sertifikaları, ACME kayıtlarını ve erişim listelerini değiştirme, sertifika indirme, CDN IP aralıklarını yenileme                                                                                    | evet            | evet            | hayır                              | hayır                                       |
| Ayarları ve hesapları okuma veya değiştirme, denetim kaydını okuma                                                                                                                                             | evet            | hayır           | hayır                              | hayır                                       |
| Deploy platformunun uygulamalarını, hedeflerini, deployment'larını ve container log'larını okuma                                                                                                               | evet            | evet            | hayır                              | evet, proxy listesi yoksa                   |
| Uygulama ekleme, değiştirme veya silme, ortam değişkenlerini okuma veya değiştirme, Git token'ını ayarlama veya silme, webhook secret'ını oluşturma veya silme, uygulamayı deploy etme, deployment'ı geri alma | evet            | evet            | hayır                              | hayır                                       |
| Agent hedefi ekleme, kayıt token'ını oluşturma, hedefi silme                                                                                                                                                   | evet            | hayır           | hayır                              | hayır                                       |
| Bir veritabanının parolalarını okuma, root hesabına veya bir tenant'a yeni parola verme, tenant silme                                                                                                          | evet            | hayır           | hayır                              | hayır                                       |
| Git sağlayıcı bağlantılarını okuma, bir bağlantının repository'lerini ve branch'lerini listeleme, uygulamanın webhook'unu yeniden kurma                                                                        | evet            | evet            | hayır                              | hayır                                       |
| Git sağlayıcı bağlantısı ekleme, değiştirme, bağlama veya silme, GitHub App oluşturma veya kurma                                                                                                               | evet            | hayır           | hayır                              | hayır                                       |

- Proxy listesi olmayan hesap bütün proxy'leri görür. Admin her zaman bütün proxy'leri görür. Bu yüzden admin hesabının proxy listesi olamaz.
- Proxy listesi yalnız var olan proxy'leri içerir. Var olmayan bir proxy'nin id'si `400 unknown_scope_proxy` hatası verir. Böylece yanlış yazılmış bir id, hesaba hiçbir proxy'yle eşleşmeyen bir liste bırakmaz.
- Hesabın listesinde olmayan proxy, bu hesap için yoktur. Yönetim API'si `404 id_not_found` döndürür.
- Proxy listesi olan editör, paylaşılan bir portta görmediği bir proxy'nin host'uyla eşleşebilen virtual host'lara sahip bir proxy'yi kaydedemez. Böyle bir kayıt `403 forbidden` alır. r3v3rs3 her kalıbın eşleştiği host'ları karşılaştırır, bu yüzden bir wildcard veya regex, görmediği proxy'nin host'unu farklı bir yazımla alamaz. r3v3rs3'ün ayrık olduğunu kanıtlayamadığı çift çakışma sayılır.
- Rolün izin vermediği işlem `403 forbidden` alır.
- Viewer, admin API'ye gönderdiği GET dışındaki her istek için, istek gövdesi okunmadan `403 forbidden` alır. İstisnalar şunlardır: kendi passkey'leri ve API token'ları ile yalnız sonuç hesaplayan istekler. Bu istekler proxy dry run'ı, bir proxy'nin gRPC reflection ve sağlık kontrolü, sertifika kapsam kontrolü ve güvenlik header analizidir.
- WebUI, rolün açamadığı sayfaları gizler.
- Proxy listesi olan editör, kendi proxy'leri için bir erişim listesi seçebilir. Erişim listesinin içeriğini yalnız erişim listelerini değiştirebilen hesap değiştirir.
- Bir hesap proxy'yi silince r3v3rs3 proxy'yi her hesabın proxy listesinden kaldırır.
- Proxy listesi olan hesap, deploy platformuna gönderdiği her istek için `403 forbidden` alır.
- Yönetim API'si secret ortam değişkeninin değerini hiçbir zaman döndürmez.
- Uygulama değiştirebilen hesap, bir [Compose uygulamasının](@/reference/platform.tr.md#compose-kaynagi) Compose dosyası üzerinden host'u ele geçirebilir, çünkü r3v3rs3 Compose dosyasının ayarlarını kısıtlamaz. Bir [agent hedefinde](@/reference/platform.tr.md#agent-hedefleri) bu host, agent'ın host'udur.

## Kurallar

- Parola en az 8 karakter olmalıdır.
- Kullanıcı adı 1 ile 64 karakter arasındadır. `:`, `/`, boşluk veya kontrol karakteri içeremez.
- En az bir admin hesabı kalır. Son admin'i kaldıran değişiklik `400 last_admin` alır.
- Bir hesap kendini silemez ve kendi rolünü değiştiremez. Yönetim API'si `400 cannot_change_own_account` döndürür.
- Rol, proxy listesi veya parola değişince değişiklikten önce açılan oturumlar sona erer. Bu kural yönetim paneli oturumlarına ve proxy'lerin Panel Oturumu girişlerine uygulanır.
- Yeni parola, hesabın passkey'lerini siler. Parolayı başka bir admin değiştirdiğinde de aynı kural geçerlidir. Böylece hesaba kendi passkey'ini ekleyen biri erişimini kaybeder. Passkey'lerinizi yeni parolayla yeniden ekleyin.
- Kendi parolasını değiştiren hesap mevcut parolayı, TOTP açıksa TOTP kodunu da gönderir. Passkey ekleyen veya silen hesap için de aynı kural geçerlidir. Yanlış değer `400 invalid_login_credentials` alır ve başarısız giriş sayılır. Bu yüzden tekrarlanan yanlış değerler `429 too_many_login_attempts` alır.
- Bir TOTP kodu yalnız bir kez çalışır. Az önce giriş yaptıysanız sonraki kodu bekleyin. Bu süre en fazla 30 saniyedir.
- r3v3rs3, hesabın TOTP secret'ını `r3v3rs3.key` ile mühürler. Bu yüzden `r3v3rs3.db` dosyasının kopyası tek başına ikinci faktörü vermez. 3.10.2'den sonraki bir sürüm ilk açılışında, eski sürümün düz metin olarak sakladığı secret'ları mühürler. Anahtar dosyası bir secret'ı açamazsa hesap TOTP adımında reddedilir ve secret, onu açan anahtar için veritabanında kalır. 3.10.2 ve önceki sürümler mühürlü secret'ı okuyamaz. Bu yüzden eski bir sürüme dönüldüğünde TOTP kullanan hesap giriş yapamaz.
- Silinen hesabın oturumları sona erer.

Kullanıcı hesapları, parola hash'leri, geçiş anahtarları (passkey) ve API token'ları birleşik SQLite veritabanında (`r3v3rs3.db`) güvenli bir şekilde saklanır. Mevcut bir `accounts.toml` dosyası varsa başlangıçta otomatik olarak SQLite'a aktarılır ve migrasyonu yapılır.

## Hesap oluşturma

WebUI'daki "Hesaplar" sayfası hesapları listeler, ekler, değiştirir ve siler. Bu sayfayı yalnız admin açar. TOTP'si açık bir hesap eklediğinizde sayfa TOTP secret'ını bir kez gösterir. Secret'ı o anda doğrulama uygulamanıza ekleyin.

Komut satırında `add-user` bir hesap ekler. `--role` verilmezse hesap admin olur:

```bash
$ r3-server add-user alice --role editor
$ r3-server add-user bob --role viewer --totp
```

`--role` şu değerleri kabul eder: `admin`, `editor` veya `viewer`. `--password` verilmezse komut parolayı sorar. Komut satırından eklenen hesabın proxy listesi olmaz. Proxy listesini "Hesaplar" sayfasında veya yönetim API'si ile ayarlayın.

## Yönetim API'si

Bu endpoint'leri yalnız admin hesabı çağırabilir.

| Endpoint                          | İşlem                                                             |
|-----------------------------------|-------------------------------------------------------------------|
| `GET /api/accounts`               | Hesapları rol, proxy listesi ve TOTP durumuyla listeler.          |
| `POST /api/accounts`              | Bir hesap ekler. TOTP açıksa yanıt `totp_secret` alanını taşır.   |
| `PUT /api/accounts/{username}`    | Rolü, proxy listesini ve isteğe bağlı olarak parolayı değiştirir. |
| `DELETE /api/accounts/{username}` | Hesabı siler.                                                     |

```bash
$ curl -b cookies.txt -H 'Content-Type: application/json' \
    -d '{"username":"alice","password":"correct horse","role":"editor","proxies":["a1b2c3d"],"totp":false}' \
    http://localhost:46492/api/accounts
$ curl -b cookies.txt -X PUT -H 'Content-Type: application/json' \
    -d '{"role":"viewer"}' \
    http://localhost:46492/api/accounts/alice
```

`proxies` alanı olmayan güncelleme proxy listesini kaldırır. `password` alanı olmayan güncelleme parolayı korur. Kendi hesabınızın yeni parolası için `current_password`, TOTP açıksa `totp_code` alanı da gerekir.

| Yanıt                           | Neden                                                                                         |
|---------------------------------|-----------------------------------------------------------------------------------------------|
| `400 password_too_short`        | Parola 8 karakterden kısadır.                                                                 |
| `400 invalid_username`          | Kullanıcı adı kurallara uymuyor.                                                              |
| `400 invalid_account_scope`     | Admin hesabına proxy listesi verilmiştir.                                                     |
| `400 invalid_login_credentials` | Kendi parolanızı değiştiriyorsunuz ve `current_password` veya `totp_code` eksik ya da yanlış. |
| `429 too_many_login_attempts`   | `current_password` veya `totp_code` çok fazla kez yanlış gönderildi.                          |
| `409 account_exists`            | Bu kullanıcı adına sahip bir hesap var.                                                       |
| `404 account_not_found`         | Bu kullanıcı adına sahip hesap yok.                                                           |

`GET /api/session`, giriş yapmış hesabın kullanıcı adını, rolünü ve proxy listesini döndürür.

## WebAuthn ve Passkey

r3v3rs3, parola ve TOTP kimlik doğrulamasının yanında donanım güvenlik anahtarları, Touch ID, Face ID ve biyometrik cihaz anahtarlarını (FIDO2 / WebAuthn, ES256 P-256) destekler.

### Passkey Ekleme

1. WebUI'da oturum açın ve **Hesaplar** sayfasına gidin.
2. Hesabınızı düzenleyin veya passkey yönetim bölümündeki **Passkey Ekle** butonuna tıklayın.
3. Açıklayıcı bir etiket girin (örneğin "MacBook Touch ID" veya "YubiKey 5C") ve tarayıcının biyometrik/güvenlik anahtarı onayını verin.
4. r3v3rs3, genel anahtarı kaydeder ve replay saldırılarına karşı monotonik sayaç takibi başlatır.

Passkey eklemeden veya silmeden önce hesabınızın formunda **Mevcut parola** alanını doldurun. TOTP açıksa **TOTP Kodu** alanını da doldurun. Yeni bir passkey oturumlarınızı, API token'larınızı ve MCP bağlantılarınızı kapatmaz. Silinen passkey başka birinin elinde olabilir. Bu yüzden bir passkey silinince hepsi kapanır ve panel yeniden giriş yapmanızı ister.

Passkey'i yalnız giriş yapılmış oturum ekler veya siler. API token'ı ve OAuth access token'ı, `edit` yetkisi olsa bile `403 forbidden` alır, çünkü passkey, token silindikten sonra da geçerli kalır.

> [!NOTE]
> WebAuthn, HTTPS veya `http://localhost` gerektirir. Web tarayıcıları doğrudan IP adresleri (örn. `127.0.0.1`) üzerinde passkey oluşturulmasına izin vermez.

### Passkey'in Adresi

Bir passkey, panelin yalnız tek bir adresinde çalışır. Şema, host ve port birebir aynı olmalıdır. Başka bir port, `https` yerine `http` veya bir alt alan adı farklı bir adrestir. Bu kural, aynı host'un başka bir portundaki sayfanın passkey'inizle panele girmesini engeller.

| Genel adres (`public_url`) | Passkey nerede eklenir   | Passkey ile nerede giriş yapılır     |
|----------------------------|--------------------------|--------------------------------------|
| Ayarlı                     | Yalnız genel adreste     | Yalnız genel adreste                 |
| Ayarlı değil               | Paneli açtığınız adreste | Yalnız passkey'i eklediğiniz adreste |

- Panelin adresi değişince parolanızla giriş yapın, eski passkey'i silin ve yeni adreste yeni bir passkey ekleyin.
- Genel adres ayarlı değilse 3.10.2 veya daha eski bir sürümde eklenen passkey ile giriş yapılmaz, çünkü o sürümler passkey'in adresini kaydetmiyordu. Parolanızla giriş yapın, passkey'i silin ve yeniden ekleyin. Genel adres ayarlıysa passkey o adreste çalışmaya devam eder.
- Panelin önündeki bir reverse proxy, `Host` header'ında kendi adını gönderiyorsa **Ayarlar** sayfasındaki **Genel adres** alanına tarayıcıda açtığınız adresi yazın. Genel adres yoksa panel yeni passkey'i `400 invalid_passkey` ile reddeder.

### Passkey ile Giriş Yapma

Giriş ekranında **Passkey ile giriş yap** butonuna tıklayın. Destekleyen tarayıcılar kullanıcı adı veya parola yazmaya gerek kalmadan yerleşik anahtar (resident key) ile doğrulamayı tamamlar. İsteğe bağlı olarak kullanıcı adınızı yazarak da passkey onayınızı verebilirsiniz.

### API Endpoint'leri

| Endpoint                        | Yöntem | İşlem                                                                                                                            |
|---------------------------------|--------|----------------------------------------------------------------------------------------------------------------------------------|
| `/api/auth/passkey/challenge`   | `GET`  | Kimlik doğrulama veya kayıt için tek kullanımlık rastgele challenge üretir.                                                      |
| `/api/auth/passkey/register`    | `POST` | Giriş yapmış kullanıcı için yeni üretilen passkey kaydını tamamlar. Gövdede `current_password`, TOTP açıksa `totp_code` gerekir. |
| `/api/auth/passkey/{id}/delete` | `POST` | Credential ID ile kayıtlı bir passkey'i siler. Gövdede `current_password`, TOTP açıksa `totp_code` gerekir.                      |
| `/api/login`                    | `POST` | İmzalanmış WebAuthn kanıtı ve istemci verisi ile `LoginMethod::Passkey` üzerinden oturum açar.                                   |

## API Token'ları

r3v3rs3, otomasyon betikleri, CI/CD süreçleri ve Prometheus izleme araçlarının oturum çerezlerine ihtiyaç duymadan güvenle istek atabilmesi için kalıcı kişisel API token'ları sunar.

### Kapsamlar ve Yetkiler

- **`read`** (Okuma): Yalnızca okuma yetkisi verir (`Role::Viewer`). Bir okuma token'ı yapılandırmayı değiştiremez, yeni proxy veya app ekleyemez. Hesabın API token'larını listeler, ancak token oluşturamaz ve silemez. Aynı sınır, `edit` yetkisi olmayan OAuth access token'ı için de geçerlidir.
- **`edit`** (Düzenleme): Hesabın tam işlem yetkilerini devralır (`Role::Admin` veya `Role::Editor`). `Role::Viewer` rolündeki hesaplar düzenleme token'ı oluşturamaz.

### Token Güvenliği

- Her token `r3v_` öneki ve ardından gelen rastgele 32 alfasayısal karakterden oluşur.
- Ham token değeri yalnızca oluşturulduğu anda bir kereye mahsus ekranda gösterilir. `r3v3rs3.db` veritabanında yalnızca SHA-256 özeti saklanır.
- Token'lar WebUI'daki **Hesaplar** sayfasında hesabınızı düzenleyerek veya aşağıdaki API uç noktaları aracılığıyla dilediğiniz zaman oluşturulabilir veya silinebilir.

### Kullanım Örneği

Token'ı standart HTTP `Authorization` başlığında Bearer olarak iletin:

```bash
$ curl -H "Authorization: Bearer r3v_a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6" \
    http://localhost:46492/api/proxies
$ curl -H "Authorization: Bearer r3v_a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6" \
    http://localhost:46492/api/metrics
```

### API Endpoint'leri

| Endpoint                | Yöntem   | İşlem                                                                                |
|-------------------------|----------|--------------------------------------------------------------------------------------|
| `/api/auth/tokens`      | `GET`    | Giriş yapmış hesabın aktif API token'larını listeler.                                |
| `/api/auth/tokens`      | `POST`   | Yeni bir API token'ı (`name`, `scope`) oluşturur ve ham anahtarı tek seferlik döner. |
| `/api/auth/tokens/{id}` | `DELETE` | ID'si verilen API token'ını iptal eder ve siler.                                     |

[Denetim kaydı](@/reference/administration.tr.md#denetim-kaydi) her hesap değişikliğini ve her girişi kaydeder.
