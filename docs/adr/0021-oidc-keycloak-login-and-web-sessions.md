# ADR-0021: OIDC（Keycloak）のログインと Web のセッション

**Date**: 2026-11-01
**Status**: accepted（計画 10 の案 A と §7 の推奨の答えをユーザーが承認、2026-11-01。M2 の MR1 で記録。ADR-0019 と ADR-0015 を改訂する）
**Deciders**: Masaki Fujikawa（ユーザー）、Claude

## 背景

M2 で Web の画面を入れる（計画 10）。ブラウザの利用者を認証する仕組みがまだない。M1 の認証は個人アクセストークン
（ADR-0019）だけで、`git` と API と `gstn` はそれで動いている。

- IoT プラットフォームにはポータルがあり、**Keycloak の OIDC で 1 回だけログインする**形にそろえる（計画 09 §8、W17、
  ユーザーの指示 2026-10-31）。Keycloak の realm は IoT プラットフォームのものを共有し、アプリごとに OIDC のクライアントを持つ。
  Keycloak が社内の AD をまとめるので、GitStation は LDAP に直接つながない。
- `forge.users` にはパスワードの列がない。ローカルのパスワードのログインは作らない。緊急時の入口は `gstn` とトークン。
- 前提として確かめたこと（作業ツリー、2026-11-01）:
  - `forge_auth::Credential::Session` は「すべてのスコープ」として既にある（`model.rs`）。
  - forge-web の `auth.rs` は、別の仕組みが置いたプリンシパルの上に `Authorization` があると `ambiguous`（401）にする（ADR-0019 の
    Amendment D3 MR3）。セッションの席は用意されている。
  - `forge.users` には `employee_number`（UNIQUE、1〜64 文字）、`external_id`、`auth_source`（CHECK `local`|`ldap`）、
    `email`（人間は必須、`lower(email)` で UNIQUE）がある。
  - すべての 401 に `WWW-Authenticate: Basic` と `Bearer` が付く（`error.rs`）。このままではブラウザの fetch で
    パスワードの入力画面が出る（ADR-0019 の Amendment M2 で直す）。
  - 設定には `web.*` と `auth.*` の名前空間がまだない（`config.rs` の `NAMESPACES`）。ADR-0015 が参照する `web.base_url` も
    まだ実装されていない（墓標の 302 は相対パスで組んでいる）。

## 決定

### 1. 方式: GitStation のサーバー側のセッション（計画 10 の案 A）

- Keycloak の OIDC（**認可コード + PKCE（S256）、confidential client**）でログインし、GitStation が自分のセッションを発行する。
  ブラウザが持つのは HttpOnly の Cookie だけで、Keycloak のトークンを JavaScript に置かない。
- Keycloak のアクセストークンは使わない（API は Keycloak の JWT を検証しない）。リフレッシュトークンは「Keycloak のセッションが
  生きているか」の確認にだけ使う（§7）。
- Keycloak が落ちても、ログイン済みのセッション、`git`、トークンの API は動き続ける（計画 09 §8.2）。新しいログインだけができない。

### 2. クレートと依存の向き

- 新しい機能クレート **`forge-oidc`**: OIDC のクライアント（discovery、JWKS、PKCE、state、トークンのエンドポイント、
  ID トークン・ログアウトトークンの検証）、利用者の結び付けと作成の手順、セッションの発行の手順。
- 向き: `forge-web → forge-oidc → forge-auth / forge-db → forge-core`。forge-hosting と同じ段の機能クレートで、forge-hosting には
  依存しない（機能クレートどうしは依存しない）。forge-auth は純粋なまま（I/O なし）。
- forge-web がセッションの照合に使うのは forge-core のトレイト **`SessionAuthenticator`**（トークンの `Authenticator` と同じ形。
  `forge serve` が forge-db の実装を注入する）。
- HTTP のクライアントは `reqwest`（rustls、ring。forge-client と同じ 0.12 系）。
  - 社内の CA は `auth.oidc.ca_file` で渡す。公開 CA のルートは入れない（Keycloak は社内の CA の証明書を使う）。
  - `no_proxy()`（環境変数のプロキシで外へ出ない）。リダイレクトに従わない。応答の本文は 1 MiB まで。
  - 接続先は discovery の文書の値のうち、`issuer` と同じオリジンのものだけを使う（違えば FG-AUTH-0015 `reason=endpoint_origin`。
    discovery の改ざん・誤設定で別のホストへ資格情報を送らない）。

### 3. ログインの流れ

1. `GET /-/auth/login?next=`（公開、Action `WebLogin`、Resource `Instance`）
   - `state`（256 bit）、`nonce`（256 bit）、PKCE の `code_verifier`（S256）を作る。乱数は OS の CSPRNG。
   - 3 つと `next` と作成時刻を AES-256-GCM（鍵は §7 の用途 `oidc-state`）で暗号化した Cookie **`__Host-gstn_oidc`** に入れる
     （HttpOnly、Secure、SameSite=Lax、`Path=/`、Domain なし、Max-Age 600 秒）。
     - **計画 10 の `Path=/-/auth/` は採らない**: `__Host-` の接頭辞は `Path=/` を必須とし、それ以外はブラウザが Cookie を捨てる。
       `__Secure-` にして Path を絞ると、同じサイトの別のサブドメインが `Domain=` 付きで自分の state の Cookie を押し込める
       （ログイン CSRF）。10 分で消える小さな Cookie なので、全パスに付く負担は受け入れる。
   - `next` は相対パスだけ（`/` で始まり、`//` と `/\` で始まらず、CR / LF / 制御文字を含まない）。ADR-0015 の規則で解析できる
     ものだけを受け付け、それ以外はホーム（`/`）にする（拒否の理由はログの `reason=next_rejected`）。
   - Keycloak の `authorization_endpoint` へ 302。`response_mode` は `query`（`form_post` は SameSite=Lax の Cookie が
     付かないので使わない）。`scope=openid`。
   - 開始の回数を制限する（接続の相手のアドレスごと。FG-WEB-0010、429）。相手のアドレスの取り方は ADR-0019 の未決
     （プロキシの構成）と一緒に決め、それまでは TCP の相手のアドレスを使う。
2. `GET /-/auth/callback`（公開、`WebLogin`）
   - `__Host-gstn_oidc` を復号し、`state` を定数時間で比べる。Cookie がない・復号できない・期限切れ・不一致、IdP からの
     `error` は **FG-AUTH-0011**（400、`reason` で区別）。Cookie はどの結果でも消す（1 回だけ使える）。
   - トークンのエンドポイントを呼ぶ（5 秒。`client_secret_basic`、`code_verifier`）。
   - ID トークンを検証する（§9）。失敗は **FG-AUTH-0012**（401）。
   - 入場の判定: **`authorize(Principal::anonymous(), Action::SessionCreate, Resource::Admission { access_role, account })`**。
     `account` は `New`（結び付けの結果、作る）/ `Active` / `Disabled` / `NotHuman`。allow は「`access` のロールがある」
     かつ `New` か `Active` だけ。拒否は **FG-AUTH-0013**（403、`reason=no_access_role|user_disabled|not_human`）。
     判定は `authorize()` の 1 か所で、権限の表に allow と deny の行を持つ。
   - 結び付け（§4）→ セッションの発行（§5）→ `next` へ 302（`Cache-Control: no-store`）。
3. ログイン CSRF は `state` と専用の Cookie の組で防ぐ。**ログインのたびに新しいセッションを作る**（既存のセッションの Cookie が
   あれば、その行を `reason=logout` で失効させる。固定化の防止）。
4. `access` のロールは ID トークンの `resource_access.<client_id>.roles` から読む。Keycloak のクライアントには、クライアントロールを
   **ID トークンに入れる mapper** を設定してもらう（§13）。

### 4. 利用者の結び付け（`forge.user_identities`）

計画 09 §8.1 の原則: **`sub` が主キー、既存の利用者とは社員番号で結ぶ、メールアドレスだけでは結ばない。**
（2026-11-01 の設計レビューで強めた: 自動の結び付けは、社員番号 **と** 確かめたメールの両方が一致し、相手が管理者でもボットでもないときだけ。下の 2。）

- 新しい表 `forge.user_identities`（マイグレーションは追記。ADR-0014）
  - 列: `id`、`user_id`（FK）、`issuer`（text、1〜255）、`subject`（text、1〜255）、`linked_at`、`last_login_at`。
  - UNIQUE: (`issuer`, `subject`) と (`user_id`, `issuer`)（1 人は 1 つの IdP に 1 つの ID だけ）。
  - 監査の対象（台帳 `tables.toml`、`audit_resource = "user"`、`audit_id_column = "user_id"`）。`last_login_at` の更新は監査しない。
  - `forge_app`: SELECT・INSERT・UPDATE(`last_login_at`)。DELETE なし（結び直しは承認制の CLI が監査付きで行う）。
    `forge_ro`: `subject` を除く列（`sub` は IdP の利用者の識別子で、読み取りの経路に要らない）。
  - 計画 09 §8.2 の「利用者の表に外部の ID を足す」は、別の表にする形で満たす。`users.auth_source` の CHECK は変えない。
    OIDC で作った利用者は `auth_source = 'local'`、`external_id` は NULL のままにする。**`auth_source` はもうログインの方式を
    表さない**（列は D1 の名残。方式は `user_identities` の行の有無で分かる）。列の整理は、LDAP を使わないことが確定した後の
    追記のマイグレーションで行う（見送り）。
- 判定の順（同じ `ChangeTx` の中。社員番号の行は `FOR UPDATE`）:
  1. (`iss`, `sub`) の行があれば、その利用者。`last_login_at` を更新する。
  2. 社員番号の claim（設定 `auth.oidc.employee_number_claim`、既定 `employee_number`）が、**まだこの IdP に結ばれていない**
     利用者の `employee_number` と一致したときは、**次の条件をすべて満たすときだけ** 自動で結ぶ（監査 `user.identity_linked`、
     `details` に `issuer`、`via=employee_number`。`sub` は入れない）。
     - Keycloak の側で、社員番号の属性が **管理者だけが変えられる**（利用者が自分で編集できない）こと（§13 の求める形。GitStation からは
       確かめられないので、Keycloak の準備の受け入れの条件にする）。
     - ID トークンの `email_verified = true` で、`email` が GitStation の利用者の `email` と（`lower()` で）一致すること。
     - GitStation の利用者が **人間で、`is_admin = false`** であること。
     どれかが欠けるときは結ばず、作りもせず、**FG-AUTH-0014**（`reason` は下の 4。どの条件が欠けたかはログの `reason` にだけ出し、
     利用者には `user_message` と `request_id` だけを返す）。
     - 理由（レビューの HIGH）: 社員番号だけで結ぶと、IdP の側で属性を書き換えられる人（本人の編集の許可、誤った mapper、別の realm の
       取り込み）が、既存の利用者 — とくに管理者 — の GitStation のアカウントを乗っ取れる。メールの一致を重ね、特権のあるアカウントは
       自動では結ばないことで、1 つの属性の誤りだけでは乗っ取りにならないようにする。
  2a. **管理者とボット・サービスアカウントは、自動では結ばない**。結べるのは運用の CLI
     `forge admin user link-identity --user <u> --issuer <iss> --subject <sub>` だけ（承認制の Runbook `oidc-identity-link` の手順、
     監査 `user.identity_linked` の `via=operator`）。ボット・サービスアカウントは結んでも Web にログインできない（§3 の入場の判定が
     `NotHuman` で拒否する）ので、結ぶのは管理者の人間のアカウントだけになる。
  3. どれでもなければ、**最初のログインで作る**（人間）。`users::create` と同じ経路（パスのロック、墓標の確認、個人の名前空間）。
     - ユーザー名: `preferred_username` を ASCII の小文字にしただけのもの。`PathSegment::parse` を通らない、予約語、既存の名前、
       墓標と重なるときは作らない（別の名前を自動では選ばない。ADR-0015 の LDAP の自動作成と同じ規則）。
     - 表示名は `name`、なければユーザー名。メール（`email`）は必須、`email_verified = true` のものだけ。社員番号を保存する。
     - 監査は `user.created`（`details.via = "oidc"`）と `user.identity_linked` を同じ変更で書く。
  4. 次のときは **FG-AUTH-0014 IdentityLinkConflict**（409、warn、runbook `oidc-identity-link`）。`reason` はログにだけ出す:
     `username_unavailable`、`email_taken`（メールが別の利用者のもの。結ばない）、`email_mismatch`（社員番号は一致したがメールが違う）、
     `privileged_account`（社員番号が一致した相手が管理者・ボット・サービスアカウント）、`employee_number_linked`（社員番号の利用者が
     この IdP の別の `sub` に結ばれている）、`employee_number_missing`、`email_missing`、`email_unverified`。
     管理者が承認制の `forge admin user link-identity` で解く。
- **`forge admin user link-identity` は ADR-0019 §8 の単一判定点の例外を広げる**（D5 MR5 の移動・名前の変更のコマンドと同じ扱い。
  ADR-0019 の Amendment M2 の 6）。ホストの操作者が信頼の起点で、`authorize()` を通らず、actor `system`、監査の
  `actor_label = forge-cli:<OS のアカウント>`。入口は forge-oidc（または forge-hosting）の `operator_link_identity` だけで、
  `ChangeContext` の actor が `system` でなければ FG-SYS-0001 `reason=operator_not_system` で断る（HTTP から到達できない）。
  CLAUDE.md §3.4 の例外の一覧への追記は、MR4 が入るときにユーザーに確かめてから行う（この MR では変えない）。
- **社員番号の claim は必須にする**（計画 10 にない決定）: claim がないまま作ると、mapper の設定の誤りだけで、既存の全員に
  重複した利用者ができる。作った利用者は後から結び直す手段が CLI だけなので、誤りを最初のログインで止める。
- 結び付けた利用者が無効・人間でないときは、§3 の入場の判定が拒否する（結び付けの行は書かない）。
- ~~**`is_admin` は Keycloak から同期しない**（計画 10 §7 の Q2）。~~ **2026-11-24 の Amendment で改めた**:
  `auth.oidc.admin_role` を設定すると、ロールで付けた管理者をロールで付け外しする（CLI の管理者は残す。ロックの順は
  `users.admin_set` → 利用者の行で ADR-0019 §11 のまま）。設定しなければ今までどおり `bootstrap-admin` と承認制の手順だけ。
- **利用者の一括の同期はしない**。作るのは最初のログインのときだけ（計画 10 §7 の Q3）。

### 5. セッションの Cookie と `forge.web_sessions`

- Cookie: **`__Host-gstn_session`** = `gss_<public_id>_<secret>`（`public_id` は 16 桁、`secret` は 64 桁の小文字の 16 進）。
  トークン（ADR-0019 §1〜§3）と同じ部品（forge-core の `token.rs`）で作り、同じ照合（`public_id` で引き、SHA-256 を `subtle` で
  定数時間に比べる。見つからないときもダミーのハッシュで比べる）にする。接頭辞 `gss_` は秘密の走査で見つけるため。
- 属性: HttpOnly、Secure、SameSite=Lax、`Path=/`、Domain なし、Max-Age は絶対の寿命まで。
  - Lax にする理由: Kanflow などからの raw・archive への直接のリンク（トップレベルの GET）を通すため。副作用のある GET は作らない
    （ADR-0015）ので、Lax で送られる GET は状態を変えない。
  - localhost は安全な文脈なので、開発でも Secure のまま（Chrome / Edge / Firefox は `http://localhost` の Secure の Cookie を受け付ける）。
- 表 `forge.web_sessions`（マイグレーションは追記）
  - 列: `id`、`public_id`（UNIQUE）、`secret_sha256`（`bytea`、32）、`user_id`（FK）、`created_at`、`last_seen_at`、
    `idle_expires_at`、`absolute_expires_at`、`revoked_at`、`revoked_reason`（CHECK `logout`|`backchannel`|`user_disabled`|`admin`|`idp_revoked`）、
    `oidc_issuer`、`oidc_sid`、`oidc_sub`、`refresh_token_enc`、`id_token_enc`、`refresh_checked_at`、`access_role_seen_at`。
  - **`id_token_enc` は計画 10 の列に足した**: RP からのログアウトで `id_token_hint` を渡すため（§8）。ない場合 Keycloak は
    確認の画面を出す。ID トークンはサーバーの中だけで使い、JavaScript には渡さない（§8 のログアウトはサーバーが 303 で送る）。
  - **`access_role_seen_at`** も足した: `access` のロールを ID トークンで最後に確かめた時刻（§7 の「新しい ID トークンが返らない」とき）。
  - `refresh_token_enc` と `id_token_enc` は AES-256-GCM で、鍵は用途ごとに HKDF で導いたもの（§7）。関連データ（AAD）に
    `public_id` を入れ、別の行に写した暗号文を復号できないようにする。
  - `forge_app`: SELECT・INSERT・UPDATE（`last_seen_at`、`idle_expires_at`、`revoked_*`、`refresh_*`、`id_token_enc`）。DELETE は
    期限切れの掃除のジョブだけ（下記）。`forge_ro`: `secret_sha256`、`refresh_token_enc`、`id_token_enc`、`oidc_sub` を読めない。
    `guarded_objects` とスキーマの期待値に登録する。
  - 照合は書き込みのプール（ADR-0019 §3 と同じ）。`BoundedAuthenticator` と同じ同時実行の上限を通す。
- 寿命: 無操作 **4 時間**（`web.session_idle`）、絶対 **12 時間**（`web.session_absolute`）。どちらも設定でき、絶対 ≤ 24 時間。
  `last_seen_at` と `idle_expires_at` の更新は 1 分に 1 回まで（条件付きの UPDATE）。監査しない。更新の失敗は FG-DB-0002 を warn で
  出して続ける（ADR-0019 §6 と同じ）。
- 期限切れ・失効は **FG-AUTH-0001**（401、`reason=session_expired|session_revoked`）。応答で Cookie を消す（`Max-Age=0`）。
  利用者の無効は FG-AUTH-0004。行の破損は FG-DB-0019。認証中の DB の障害は FG-DB-0001（503。Cookie は消さない）。
- 監査: ログインとログアウトは監査の行 `session.created` / `session.revoked`（リソースは利用者、`details` に `reason`、`public_id`）。
  利用者は 300 人規模なので量は小さい。ドメインイベントにはしない。
- 利用者の無効化（ADR-0019 §12）と **同じ `ChangeTx`** で、その利用者の有効なセッションをすべて `reason=user_disabled` で失効させる
  （ADR-0019 の Amendment M2）。
- 掃除: 絶対の期限から 30 日を過ぎた行は、ジョブが消す（監査の行は残る）。

### 6. CSRF（2026-11-01 の設計レビューの HIGH で改めた）

「自動で付く資格情報」は Cookie だけではない。ブラウザは一度入力された **Basic の資格情報** も覚えて、以後の要求に自動で付ける。
そこで、CSRF の対策の対象を「Cookie で認証した要求」ではなく、「`Bearer` 以外の要求」と「ブラウザが送った要求」で決める。

- **`/api/v1/*` は `Authorization: Basic` を受け付けない**。トークンは `Authorization: Bearer` だけで送る（`gstn` は既に Bearer）。
  Basic は **git の Smart HTTP**（と raw・archive の git 以外のクライアント、下記）のためだけに残す。`/api/v1` の Basic は
  FG-AUTH-0001（401、`reason=basic_not_allowed`。資格情報は試さない）。ADR-0019 の Amendment M2 の 1 に記した。
- **状態を変える要求**（GET・HEAD・OPTIONS 以外）の検査は、次の 2 つを独立に行う。
  1. **ブラウザの要求の検査（資格情報を問わない）**: 要求に fetch metadata（`Sec-Fetch-Site`・`Sec-Fetch-Mode`・`Sec-Fetch-Dest` の
     どれか）か `Origin` があるときは、`Sec-Fetch-Site` があれば `same-origin` であること、**かつ** `Origin` が `web.base_url` の
     オリジン（scheme + host + port）と完全に一致すること（`Origin` がなければ拒否）。Bearer の要求でも、匿名の要求でも行う。
     git のクライアントと `gstn` はこれらのヘッダーを送らないので影響しない。
  2. **CSRF のトークンの検査**: `Authorization: Bearer` で認証した要求 **以外** はすべて対象。実際には、`/api/v1` は Basic を受け付けず、
     公開でない経路は資格情報がなければ 401 なので、通るのは `__Host-gstn_session` で認証した要求だけで、それにヘッダー
     `X-GitStation-CSRF` = HMAC-SHA256(セッションの `secret`, `"gitstation-csrf-v1"`) の 16 進を求める。`GET /api/v1/session` が返す。
     サーバーは秘密を保存しない（Cookie の秘密から毎回計算する）。定数時間で比べる。「Bearer だけを除く」と書くのは、将来ほかの
     自動で付く資格情報の方式が足されても、既定で検査の対象になるようにするため。
- 対象外は `Authorization: Bearer` の要求の 2 だけ（1 は掛かる）。`/-/auth/login`・`callback` は GET で `state` が守る。
  `POST /-/auth/backchannel-logout` は Cookie も `Authorization` も見ず、Keycloak のサーバーから届く（fetch metadata も `Origin` もない）。
  `POST /-/auth/logout`（§8）は 1 と 2 の両方が掛かる（フォームの送信なので、トークンはヘッダーではなく本文の `csrf` で受け取る）。
- 失敗は **FG-AUTH-0016 CsrfRejected**（403、`reason=token_missing|token_mismatch|origin_missing|origin_mismatch|fetch_site`）。
- SameSite=Lax は同じサイトの別のサブドメインからの要求を止めないので、トークンと `Origin` の両方を必須にする（計画 10 §8 の危険）。
- **raw と archive の 401 のチャレンジ**: 要求に `Sec-Fetch-Mode` か `Sec-Fetch-Dest` がある（ブラウザの移動・部分の読み込み）か、
  `__Host-gstn_session` の Cookie があるときは、`WWW-Authenticate` を `Bearer realm="GitStation"` だけにし、`Basic` を付けない
  （ブラウザに Basic の入力画面を出させず、個人トークンを Basic の資格情報としてブラウザに覚えさせない）。それ以外（`curl`、git 以外の
  スクリプト）には今のまま両方を付ける。Smart HTTP のルートは常に両方（git のため）。
- **MR3 に要るテスト**（`forge-web/tests/csrf_and_challenges.rs` などに書く）:
  - `/api/v1` の Basic（正しいトークンでも）→ 401 `basic_not_allowed`、`WWW-Authenticate` に `Basic` がない。Bearer は通る。
  - Cookie の状態を変える要求: トークンなし → 0016 `token_missing`、違うトークン → `token_mismatch`、別のセッションのトークン → `token_mismatch`、
    `Origin` なし → `origin_missing`、違う `Origin`（別のサブドメイン、`http`/`https` の違い、ポートの違い） → `origin_mismatch`、
    `Sec-Fetch-Site: same-site` / `cross-site` → `fetch_site`。全部そろえば通る。GET は検査しない。
  - Bearer の状態を変える要求: fetch metadata も `Origin` もなし → 通る（CSRF のトークンは要らない）。`Sec-Fetch-Site: cross-site`
    か違う `Origin` を付ける → 0016。
  - raw / archive の 401: `Sec-Fetch-Mode: navigate`、`Sec-Fetch-Dest: image`、期限切れの `__Host-gstn_session` のそれぞれで `Basic` なし。
    ヘッダーなし → `Basic` と `Bearer`。Smart HTTP の 401 は常に `Basic` あり（既存の `git_without_credentials_gets_www_authenticate_basic`）。
  - `/api/v1` の 401 は、どのヘッダーの組でも `Basic` なし。
  - `ambiguous`: `__Host-gstn_session` と `Authorization` の両方 → 401 `ambiguous`。ほかの名前の Cookie と `Authorization` → Bearer で通る（§10）。
  - E2E（MR9）: ブラウザが Basic の入力画面を出さないこと。

### 7. Keycloak の失効の反映（リフレッシュトークン）

- 鍵: **`web.session_key_file`**（ADR-0013 の秘密のファイル。`api.cursor_keys_file` と同じ形式 `<kid> <hex>`、32 バイト、
  いちばん大きい kid で暗号化し、並んでいる鍵はすべて復号に使う）。鍵がない・壊れているときは、`auth.oidc` を設定していれば起動で FG-SYS-0002。
- **用途ごとの鍵は HKDF-SHA256 で導く**（レビューの LOW）。ファイルの鍵をそのまま使わず、kid ごとに
  `HKDF(ikm = ファイルの鍵, salt = なし, info = "gitstation/web/<用途>/v1")` で 32 バイトの AES-256-GCM の鍵を作る。用途は
  `oidc-state`（state の Cookie）、`refresh-token`、`id-token` の 3 つ。1 つの用途の暗号文を別の用途の復号に通せない（AAD だけに頼らない）。
  実装は既存の `hmac` 0.12 の上の `hkdf` 0.12（RustCrypto、MIT OR Apache-2.0）を第一の候補にし、足すときに `cargo deny` で確かめる。
- 確認の時: Cookie で認証した要求で、`refresh_checked_at` が **5 分** より古いとき（操作があったときだけ。無操作の人の Keycloak の
  セッションを延ばさない）。
- **1 つのセッションで同時に 1 回だけ**: `UPDATE … SET refresh_checked_at = now() WHERE id = $1 AND refresh_checked_at < now() - 5 min
  RETURNING refresh_token_enc` で権利を取った要求だけがリフレッシュする（ほかの要求は待たずに続ける）。計画 10 にない決定:
  Keycloak の「Revoke Refresh Token」（使い回しの禁止）が有効だと、同時の 2 回のリフレッシュの片方が `invalid_grant` になり、
  正しいセッションを `idp_revoked` で失効させてしまうため。
- リフレッシュ（3 秒）の結果は、**続けてよいかを `authorize()` で決め直す**（レビューの MEDIUM。判定点を 1 つに保つ）:
  `authorize(Principal::anonymous(), Action::SessionContinue, Resource::Admission { access_role, account })`。
  - `SessionContinue` は新しい Action。Resource は `SessionCreate` と同じ `Admission` を使い、allow は「`access` のロールがある かつ
    `account = Active`」だけ（`New` はありえないので拒否。`Disabled`・`NotHuman` も拒否）。`SessionCreate` を使い回さないのは、
    `New` を許す・許さないが違い、ログと権限の表で「入場」と「継続」を区別するため。
  - 権限の表の行（MR5）: allow = ロールあり × `Active`。deny = ロールなし × `Active`、ロールあり × `Disabled`、ロールあり × `NotHuman`、
    ロールあり × `New`。
  - `account` は利用者の行（`FOR SHARE`）から読み直す。拒否はセッションを `reason=idp_revoked`（ロールなし）か `user_disabled` で失効させ、
    この要求を FG-AUTH-0001（`reason=session_revoked`）にする。
- 結果ごとの扱い:
  - **成功し、新しい ID トークンが返った** → §9 で検証する（`nonce` は見ない）。さらに **`sub` と `iss` が行の `oidc_sub`・`oidc_issuer` と
    完全に一致すること**。違えばセッションを `reason=idp_revoked` で失効させ、FG-AUTH-0012（`reason=subject_changed`、warn）をログに出す
    （IdP の異常か取り違えで、別人のセッションとして続けない）。一致すれば `access_role` をその ID トークンの claim から取り、上の判定を行う。
    allow なら新しいリフレッシュトークンと ID トークンを保存し、`access_role_seen_at = now()`。
  - **成功したが ID トークンが返らない**（Keycloak は `scope=openid` のリフレッシュで通常は返す）→ ロールは確かめられない。
    **最後に確かめた判定（`access_role_seen_at` の時点の allow）を絶対の寿命まで保ち**、`access_role` は前回の値（true）として上の判定を行う
    （`account` の変化はこれで拾う）。ログに info `forge.auth.session_refresh_without_id_token`（`public_id`、`access_role_seen_at`）を
    出す。新しいリフレッシュトークンは保存する。
  - `invalid_grant` → セッションを `reason=idp_revoked` で失効させ、この要求を FG-AUTH-0001（`reason=session_revoked`）にする。
  - 届かない・時間切れ・5xx → **ログイン済みは続ける**（計画 09 §8.2）。FG-AUTH-0015 を warn でログに出す（5 分に 1 回まで。
    権利を取った要求だけが出すので、セッションごとに 5 分に 1 回）。絶対の寿命は延ばさない。`SessionContinue` は呼ばない
    （判定の入力が新しくないため。利用者の無効化は §5 の照合が毎回見る）。
- 受け入れる遅れ: Keycloak で無効にした人が入れなくなるまで、最大 5 分（とその人の次の操作）かかる。Keycloak の管理者が
  セッションを切ればバックチャネルのログアウト（§8）ですぐ効く。計画 09 §8.5 の「次の操作から」は、バックチャネルのログアウトで満たし、
  リフレッシュは届かなかったときの補いとする。

### 8. ログアウト

- **RP からのログアウト**: **`POST /-/auth/logout`**（`SessionLogout` / `Instance`、セッションだけ、§6 の 1 と 2 の両方。レビューの LOW で
  計画 10 の `POST /api/v1/session/logout` から変えた）。
  - SPA は、本文に `csrf`（§6 のトークン）を持つ `<form method="post">` を送る（fetch ではなくページの移動にする）。
  - サーバーは行を `reason=logout` で失効させ、Cookie を消し、**303** で Keycloak の `end_session_endpoint`（`id_token_hint`、
    `post_logout_redirect_uri` = `web.base_url` + `/`、`client_id`）へ送る。URL はサーバーが discovery の値と設定から組み立てる。
    **ID トークンは JavaScript にも応答の本文にも出ない**（Keycloak への `Location` にだけ載る）。
  - CSP の `form-action` はフォームの送信の後のリダイレクトにも掛かるので、殻の CSP の `form-action` に Keycloak の
    `end_session_endpoint` のオリジンを足す（ADR-0022 §3。CSP は応答のヘッダーで、殻のバイトは変わらない）。
  - セッションがない・期限切れのときも 303 でホームへ送る（ログアウトの失敗で利用者を止めない。ログに `reason`）。CSRF の失敗は 0016。
- **バックチャネルのログアウト**: `POST /-/auth/backchannel-logout`（公開、`OidcBackchannelLogout`。Cookie も `Authorization` も見ない）。
  - 本文は `application/x-www-form-urlencoded` の `logout_token`（64 KiB まで）。
  - 検証（§9 の署名と鍵の規則）: `iss`、`aud`、`iat`（時計のずれ 60 秒、2 分より古いものは拒否）、`exp` があればその期限、
    `events` に `http://schemas.openid.net/event/backchannel-logout` があること、`sid` か `sub` があること、**`nonce` がないこと**、`jti` があること。
  - `jti` を 10 分のあいだ覚えて再送を拒む（プロセス内の上限付きの表。複数のプロセスで動かすときは DB に移す — 見送り）。
  - **`oidc_issuer = iss` の行に限って**、`sid` があれば `oidc_sid` が一致する行、なければ `oidc_sub` が一致する行を、
    `reason=backchannel` で失効させる（別の IdP の同じ `sid` / `sub` の行に触れない）。
    一致がなくても 200（Keycloak に再送させない）。
  - 不正は **FG-AUTH-0017 LogoutTokenInvalid**（400、warn）。応答は `Cache-Control: no-store`。
  - Keycloak のクライアントは「Backchannel logout session required」を有効にする（`sid` を送らせる）。

### 9. ID トークン・ログアウトトークンの検証の規則

- 署名の方式は許可リスト（`auth.oidc.signing_algs`、既定 `RS256`。足せるのは `ES256` だけ）。`none`、HS 系（`HS256` など）、
  PS 系・EdDSA など許可リストにないものは、設定の読み込みで FG-SYS-0002、トークンのヘッダーにあれば FG-AUTH-0012（`reason=alg_not_allowed`）。
- ヘッダーの `kid` は必須。JWKS の鍵は `use = sig`（または `use` なし）で、`alg` があれば一致すること。
- **`kty` と `alg` の組を固定する**（レビューの MEDIUM。forge-oidc の `ring` の `CryptoProvider` の中でも確かめる）:
  `RS256` は `kty = RSA`（`n` と `e` が必須、法は 2048〜8192 bit。ring の `RSA_PKCS1_2048_8192_SHA256`）、`ES256` は `kty = EC` かつ
  `crv = P-256`（`x`・`y` が 32 バイト。ring の `ECDSA_P256_SHA256_FIXED`）。それ以外の組は FG-AUTH-0012（`reason=key_alg_mismatch`）。
- **鍵の素材の誤りは panic にしない**: base64url として読めない、長さが違う、点が曲線の上にない、`e` が不正、JWK の JSON が壊れている —
  どれも FG-AUTH-0012（`reason=key_invalid`。JWKS 全体が読めなければ FG-AUTH-0015 `reason=invalid_json`）。provider の関数は
  `Result` だけを返し、`unwrap` / `expect` / `panic!` を持たない（workspace の clippy の規則のまま）。
- **MR4 に要るテスト**: `alg` が `none`・`HS256`（公開鍵を HMAC の鍵に使う攻撃）・`PS256`、RSA の鍵で `ES256`、EC の鍵で `RS256`、
  `crv = P-384` で `ES256`、1024 bit の RSA、`n` が base64url でない、`x` が 31 バイト、曲線の外の点、`kid` なし、知らない `kid` —
  どれも FG-AUTH-0012 になり、panic しないこと（`proptest` で壊した JWK と JWS も流す）。
- ID トークン: 署名、`iss`（discovery の `issuer` と完全一致、`auth.oidc.issuer` とも一致）、`aud` に `client_id` を含む、
  `aud` が複数なら `azp = client_id`、`exp`、`iat`、`nonce`（ログインのときだけ）、`sub`（1〜255 文字）。時計のずれは 60 秒まで。
- `sid`、`sub` は ID トークンからセッションの行に写す（§8 で使う）。

### 10. トークン・git との共存

- **Smart HTTP は Cookie を見ない**（ADR-0015）。`git` は `Authorization`（トークン）だけ。dispatcher で Cookie を受け付けるのは
  raw と archive の語だけ。
- API と raw・archive は、`Authorization` か **`__Host-gstn_session` の Cookie** のどちらか 1 つ。両方あれば `ambiguous`（401）で、
  どちらも試さない。判定に使う Cookie は `__Host-gstn_session` の名前だけ（レビューの LOW）: ほかの Cookie（`__Host-gstn_oidc`、
  同じホストの別のアプリの Cookie）は資格情報として数えず、`Authorization` と一緒にあっても `ambiguous` にしない。
  `__Host-gstn_session` が 2 つ以上あるときも `ambiguous`。
- `/api/v1` の `Authorization` は `Bearer` だけ（§6）。
- セッションのプリンシパルは `Credential::Session`（すべてのスコープ）、`is_agent = false`。
- `gstn` と MCP は今の個人トークンのまま（device flow は見送り）。
- トークンの発行（`POST /api/v1/user/tokens`、`TokenCreate`）は **セッションだけ**（トークンはトークンを作らない。
  ADR-0019 の Amendment M2）。
- `/readyz` は Keycloak を見ない（`git` と API はトークンで動き続けるため）。

### 11. Keycloak への呼び出しの時間切れ

| 呼び出し | 上限 | 失敗の扱い |
|---|---|---|
| 接続（すべての呼び出し） | 2 秒 | FG-AUTH-0015 `reason=connect_timeout` |
| discovery（起動時） | 5 秒・3 回・指数の待ち（1 秒、2 秒） | 起動は続ける。最初のログインの時に 1 回だけ取り直す（同時の要求は 1 つの取り直しを待つ）。取れなければログインは FG-AUTH-0015（503） |
| JWKS | 5 秒。キャッシュ 10 分。知らない `kid` のときの取り直しは 60 秒に 1 回まで | FG-AUTH-0015。60 秒の間に知らない `kid` が来たら FG-AUTH-0012 `reason=unknown_kid` |
| トークンのエンドポイント（コールバック） | 5 秒 | FG-AUTH-0015 |
| リフレッシュ（失効の確認） | 3 秒 | 続行（§7） |
| コールバックの全体 | 要求の時間切れ（`server` の 30 秒）の中 | FG-WEB-0002 |

- FG-AUTH-0015 IdentityProviderUnavailable は **alert**（runbook `keycloak-unreachable`）。ログには `reason`
  （`connect_timeout`、`timeout`、`status`、`body_too_large`、`invalid_json`、`endpoint_origin`、`tls`）と呼び出しの種類を出す。
  Keycloak の応答の本文はログに出さない（トークンを含みうる）。
- `forge doctor` に `auth.oidc` の検査を足す: discovery、JWKS、時計のずれ（Keycloak の `Date` との差）、`issuer` の一致、
  client の資格情報（`client_credentials` は使わないので、設定の形と秘密のファイルの権限だけ）。`auth.oidc` がなければ warn。

### 12. 設定

- 新しい名前空間 `FORGE_WEB_` と `FORGE_AUTH_`（ADR-0013。下の未知の変数は失敗）。
- `web.base_url`（必須。`https://` か `http://localhost`/`127.0.0.1`。パスなし。`Origin` の比較、`redirect_uri`、
  `post_logout_redirect_uri`、ADR-0015 の `Location` の元）、`web.session_key_file`、`web.session_idle`、`web.session_absolute`、
  `web.hsts`（ADR-0022）。
- `auth.oidc.issuer`、`auth.oidc.client_id`、`auth.oidc.client_secret_file`（秘密のファイル）、`auth.oidc.ca_file`、
  `auth.oidc.employee_number_claim`、`auth.oidc.access_role`（既定 `access`）、`auth.oidc.signing_algs`、`auth.oidc.auto_link`（既定 `true`、§13）。
  `redirect_uri` は `web.base_url` + `/-/auth/callback` に固定する（設定にしない）。
- `auth.oidc` がないとき: ログインの画面は「ログインが設定されていません（`gstn` とトークンを使ってください）」と `request_id` を出す。
  `/-/auth/login` は **FG-AUTH-0018 LoginNotConfigured**（503、info。計画 10 にないコードで、MR4 で登録する）。FG-SYS-0002 は使わない
  （500・alert は「設定が誤っている」の意味で、ログインを使わない構成はそれに当たらず、押すたびに alert が出てしまう）。
  doctor は warn。黙って無効にはしない。`auth.oidc` の値が一部だけある・誤っているときは、起動で FG-SYS-0002。

### 13. Keycloak の準備は IoT プラットフォームの側（計画 10 §7 の Q1）

GitStation は求める形を先に渡し、それまでは dev の Keycloak（§14）で作って、設定だけで切り替える。求める形:

- client `gitstation`: confidential、Standard flow のみ（implicit・direct access grants・service account は無効）、PKCE S256 必須。
- Valid redirect URI: `<web.base_url>/-/auth/callback` だけ（ワイルドカードなし）。Post logout redirect URI: `<web.base_url>/`。
- Backchannel logout URL: `<web.base_url>/-/auth/backchannel-logout`、「session required」を有効。Keycloak から GitStation へ届くこと。
- client role `access`。クライアントロールを ID トークンに入れる mapper（`resource_access.gitstation.roles`）。
- 社員番号の mapper（ID トークンの claim `employee_number`）。`email`、`email_verified`、`preferred_username`、`name`。
- **社員番号の属性と `email` は、利用者が自分で編集できないこと**（User Profile の属性の権限で `edit` は管理者だけ。アカウントの画面と
  登録の画面で変えられないこと。AD からの取り込みなら、取り込み元だけが書くこと）。§4 の自動の結び付けは、この条件を前提にする
  （レビューの HIGH）。満たせないなら `auth.oidc.auto_link = false`（既定 `true`）にし、既存の利用者との結び付けをすべて CLI で行う。
- `email_verified` は、IdP が確かめたメール（AD 由来など）にだけ `true` を付けること。
- 署名は RS256（realm の既定）。

### 14. 開発・テストの環境

- **dev の Keycloak**: `ops/dev/compose.yml` に profile **`sso`** で足す（Postgres だけのテストは今のまま）。
  - `127.0.0.1:58080`、`start-dev`。イメージはタグと digest で固定する。
  - `ops/dev/keycloak/realm-gitstation-dev.json` を取り込む: 架空の利用者（alice / bob / carol / admin、社員番号 `SYN0001`〜、
    `example.invalid` のメール）、client `gitstation`、ロール `access`（carol は持たない）、社員番号の mapper。
  - client の秘密は架空の値をファイルで渡す（`ops/dev/keycloak/client-secret.dev`、合成と明記）。
- **プロセス内の模擬の OP**: `forge-oidc` の feature `test-support` に置く（`127.0.0.1:0` の axum。discovery、JWKS、authorize、token、
  失敗の注入: 遅延、5xx、不正な JSON、鍵の差し替え）。
  - 署名の鍵: ES256 はテストごとに `ring` で作る。RS256 は合成のテスト用の鍵を `crates/forge-oidc/tests/fixtures/` に置く
    （テスト専用、ファイルの先頭に synthetic と明記。ring は RSA の鍵を作れず、`rsa` クレートは §15 の理由で入れない）。
  - nextest は Keycloak を使わない。`test-support` は forge-web の前例と同じく、`forge` のバイナリの通常の依存に入らないことを CI で確かめる。
- **E2E**（Playwright）は本物の Keycloak（`sso` の profile）で、CI のジョブとして回す（MR4・MR5）。

### 15. OIDC のクレートの選択

`search-first` と `cargo deny` / `cargo audit` で確かめた（2026-11-01。作業用のクレートで解決し、このリポジトリの `deny.toml` で検査）。

| 案 | 内容 | 保守 | ライセンス | 勧告（`cargo deny check advisories`） | 依存（通常の依存の数） |
|---|---|---|---|---|---|
| A | `openidconnect` 4.1.0（`oauth2` 5.0.0 を含む） | 1 人の保守者。4.1.0 は 2026-10-31（1 日前）、その前は 4.0.1（2025-07） | MIT | **失敗**: RUSTSEC-2023-0071（`rsa` 0.9.10、Marvin。修正版なし）が通常の依存のグラフに入る | 約 240（`rsa`、`p256`/`p384`、`ed25519-dalek`、`serde_with`、`time` など） |
| B | 自前の薄いクライアント + `jsonwebtoken` 11.1.0（`default-features = false`）+ 自前の `ring` の `CryptoProvider` | jsonwebtoken は 2026-09-16 の版、10 系から継続して保守 | MIT | 通る（`ring` は既に依存にある） | jsonwebtoken の直接の依存は `base64`・`serde`・`serde_json`・`signature`・`zeroize` だけ |
| B' | B と同じで、jsonwebtoken の `rust_crypto` | 同上 | 同上 | 失敗（`rsa` が入る） | — |
| B'' | B と同じで、jsonwebtoken の `aws_lc_rs` | 同上 | 通る（`aws-lc-sys` の複合ライセンスは許可リストで通る） | 通る | 2 つ目の暗号のライブラリ（C のビルド）が入る |
| C | `ring` だけで JWS を自前で検証 | — | — | 通る | 最小 |

- 確かめたこと:
  - `cargo deny 0.20.2`、`cargo-audit 0.22.2` が入っている。A を足した作業用のクレートで `cargo deny check advisories` が
    RUSTSEC-2023-0071 で失敗した。このリポジトリの `deny.toml` は勧告の無視を持たず、`rsa` は今の解決済みのグラフにない
    （`Cargo.lock` に `sqlx-mysql` の名残として載るだけで、`.cargo/audit.toml` がそれを理由に無視している）。A を入れると、その無視が
    「実際に使う依存」に掛かることになる。
  - `cargo audit` は、このリポジトリの `.cargo/audit.toml` の無視が効くので A でも何も出なかった。判断は `cargo deny` の結果で行う。
  - workspace の `rust-version` は 1.85 だが、`openidconnect` 4.1 も `jsonwebtoken` 10 / 11 も 1.88 を要する。ツールチェーンは
    1.99.1 なので作れるが、MR4 で `rust-version` を 1.88 以上に上げる。
  - `openidconnect` はバックチャネルのログアウトトークンの検証を持たないので、A でもログアウトには別の JWT の検証が要り、
    検証の仕組みが 2 つになる。
  - jsonwebtoken 11 は、暗号のバックエンドの feature がなく `CryptoProvider` も入れていないと、検証の時にライブラリの中で `panic!` する。
- **推奨と決定: B**。
  - discovery・JWKS・PKCE・state・トークンのエンドポイントは自前で書く（`reqwest`、`sha2`、`base64`、`getrandom`、`aes-gcm` は
    既に依存にある）。量は数百行で、時間切れ・失敗の分類（§11）・ログの規則を契約どおりにそろえやすい。
  - JWS の解析・`exp` などの検証・JWK の扱いは `jsonwebtoken` 11 に任せ、署名の検証だけを `forge-oidc` の `ring` の `CryptoProvider`
    （RS256、ES256 の検証だけ。署名の生成は持たない）で行う。
  - `panic!` の経路を閉じる: 検証器（`forge_oidc::JwtVerifier`）の作成の関数だけが `CryptoProvider::install_default()` を呼び、
    検証器を作らずに検証する経路を持たない。既に別の provider が入っていたら（自分のものでなければ）FG-SYS-0001 で起動を止める。
    テストで「作成の前に検証できない」ことを型で、「2 回目の作成が通る」ことを実行で確かめる。
  - 版は `=11.1.0` の形で固定し、上げるときは `cargo deny` と、この節の再確認を MR に書く。
- A を採らない理由: `rsa`（RUSTSEC-2023-0071、修正版なし）を実際に使う依存として入れることになり、`deny.toml` に無視を足す必要がある。
  影響は秘密鍵の操作の時間差で、公開鍵での検証には当たらないが、「勧告の無視なし」の方針を崩す。依存が約 240 増え、
  4.1.0 は公開から 1 日しか経っていない。

### 16. エラーコード（登録は使う MR で。今は登録しない）

番号は登録の時の次の空き（今は FG-AUTH-0011、FG-WEB-0010、FG-REPO-0023 が次）。`errors.toml` に cause / diagnosis / fix /
runbook / test を書き、カタログは生成する。

| コード | 名前 | HTTP | 重さ | runbook | 登録する MR |
|---|---|---|---|---|---|
| FG-AUTH-0011 | LoginStateInvalid（state・PKCE・nonce・期限、IdP からの `error`） | 400 | info | — | MR4 |
| FG-AUTH-0012 | IdTokenInvalid（署名・iss・aud・exp・azp・kid・alg・鍵の素材・リフレッシュでの `sub` の変化） | 401 | warn | `oidc-login` | MR4 |
| FG-AUTH-0013 | LoginNotPermitted（`SessionCreate` の拒否） | 403 | info | — | MR4 |
| FG-AUTH-0014 | IdentityLinkConflict | 409 | warn | `oidc-identity-link` | MR4 |
| FG-AUTH-0015 | IdentityProviderUnavailable | 503 | **alert** | `keycloak-unreachable` | MR4 |
| FG-AUTH-0016 | CsrfRejected | 403 | info | — | MR3 |
| FG-AUTH-0017 | LogoutTokenInvalid | 400 | warn | `oidc-login` | MR5 |
| FG-AUTH-0018 | LoginNotConfigured（`auth.oidc` がない。§12。計画 10 に足した） | 503 | info | — | MR4 |
| FG-WEB-0010 | RateLimited（ログインの開始、resolve の `prefix=true`） | 429 | info | — | MR4 |

既存のコードの再利用: FG-AUTH-0001（`session_expired`・`session_revoked`）、FG-AUTH-0004（無効の利用者）、FG-DB-0019（セッションの行の
破損）、FG-SYS-0002（設定・鍵のファイルの誤り）、FG-DB-0001（認証中の DB）、FG-DB-0002（`last_seen_at` の更新の失敗）、
FG-WEB-0002（コールバックの時間切れ）。

### 17. 新しい Action と権限の表の行（MR3〜MR6 で `matrix_rows.rs` に足す）

| Action | Resource | 主な allow / deny |
|---|---|---|
| `WebLogin` | `Instance` | 公開（匿名も可） |
| `SessionCreate` | `Admission { access_role, account }` | allow: ロールあり × `New` / `Active`。deny: ロールなし、`Disabled`、`NotHuman` |
| `OidcBackchannelLogout` | `Instance` | 公開（判定は JWT の検証の後）。資格情報を見ない |
| `SessionContinue` | `Admission { access_role, account }` | §7。allow: ロールあり × `Active`。deny: ロールなし、`Disabled`、`NotHuman`、`New` |
| `SessionRead` / `SessionLogout` | `Instance` | セッションだけ。deny: トークン、匿名 |
| `SessionList` | **`Session { owner }`**（新しい Resource） | allow: 本人（セッション）、管理者（`admin` スコープ、管理のルート）。deny: 匿名、トークン（利用者のルートはセッションだけ）、他人、無効な利用者、`admin` のない管理者のトークン |
| `SessionRevoke` | **`Session { owner }`** | allow: 本人（セッション）、管理者（`admin` スコープ、管理のルート）。deny: 他人（見つからない扱いの 404）、匿名、無効な利用者、`admin` のない管理者のトークン、エージェント |

- 計画 10 §5 の「`GET /api/v1/user/sessions` を `SessionRevoke`、Resource を `Token { owner }`」は変えた（レビューの MEDIUM）:
  一覧は **`SessionList`** に分け、Resource はトークンと混ぜない **`Resource::Session { owner }`** にする。ルート:
  `GET /api/v1/user/sessions`（`SessionList`、本人）、`DELETE /api/v1/user/sessions/{id}`（`SessionRevoke`、本人）、
  `GET /api/v1/admin/users/{id}/sessions`（`SessionList`、管理者）、`DELETE /api/v1/admin/users/{id}/sessions`（`SessionRevoke`、管理者、一括）。
  他人のセッションの id は、利用者のルートでは行を読んだ後の `authorize()` の拒否を FG-REPO-0005 と同じ形の 404 にそろえる。
  一覧に秘密・ハッシュ・`refresh_token_enc`・`oidc_sub` は出さない（`public_id`、作成・最後の操作・期限、現在のセッションかどうかだけ）。

## 検討した案

| 案 | 内容 | 判断 |
|---|---|---|
| **A（採用）** | GitStation のサーバー側のセッション（Cookie）、Keycloak は入口と失効の確認だけ | Keycloak の障害でもログイン済みは続く。失効は DB の行で、理由がログの `reason` に出る |
| B | BFF が Keycloak のアクセストークンを持ち、API に Bearer で渡す | API がすべて JWT の検証を要する。更新に失敗すると全員が止まる |
| C | SPA が公開クライアントとしてトークンを持つ | XSS でトークンが盗まれる。CSP があってもトークンを JS に置かない |
| D | LDAP に直接つなぎ、ローカルのパスワードも持つ（計画 01 の元の M2） | ポータルの 1 回のログインにならない。パスワードの保管と総当たりの対策が要る。Keycloak が AD をまとめる |

## 結果

- ブラウザは Cookie だけを持ち、`git`・`gstn`・MCP はトークンのまま。Keycloak の障害で止まるのは新しいログインだけ。
- 依存の向きは保つ（forge-oidc は機能クレート、forge-auth は純粋なまま）。
- 失敗は FG-AUTH-0011〜0018 と既存のコードに分かれ、どれも `request_id` と `reason` で追える。

**受け入れたリスク**

- Keycloak で無効にした人のセッションは、バックチャネルのログアウトが来なければ最大 5 分と次の操作まで残る（§7）。
- 処理中のリクエストは、失効の後もそのリクエストの間は完了しうる（ADR-0019 と同じ）。
- `jti` の再送の拒否はプロセス内の表なので、プロセスの再起動の直後は 10 分以内の同じログアウトトークンを受け付けうる（結果は同じ失効なので害はない）。
- 合成の RS256 の秘密鍵をテストの固定のファイルとして持つ（秘密の走査の許可リストに載せる）。

## 見送り

- `gstn auth login` のデバイスフロー。
- Keycloak からの管理者の同期、利用者の一括の同期。
- `users.auth_source` の整理。
- `jti` の表の DB への移動（複数のプロセスで動かすとき）。
- 接続の相手ごとの回数の制限で、プロキシの後ろの送信元を使うこと（ADR-0019 の未決と一緒に決める）。

## 影響するエラーコードと Runbook

- 追加（§16、各 MR で登録）: FG-AUTH-0011〜0018、FG-WEB-0010。
- Runbook 追加: `oidc-login`（FG-AUTH-0012・0017）、`oidc-identity-link`（FG-AUTH-0014、`link-identity` の承認の手順）、
  `keycloak-unreachable`（FG-AUTH-0015）。
- Runbook 更新: `user-offboarding`（無効化でセッションも失効する。Keycloak の側の無効化との順序）。

## レビューで変えた点（2026-11-01、`70f5397` の設計レビュー: BLOCK、HIGH 2 件）

| # | 重さ | 指摘 | 変えたところ |
|---|---|---|---|
| 1 | HIGH | Basic の資格情報もブラウザが自動で付けるので、「`Authorization` の要求は CSRF の対象外」が成り立たない | §6: `/api/v1` は Basic を拒否（`basic_not_allowed`）、CSRF のトークンの対象外は Bearer だけ、fetch metadata か `Origin` のある状態を変える要求は資格情報を問わず `Origin` / `Sec-Fetch-Site` を検査、raw・archive はブラウザの要求と Cookie 付きの要求に `Basic` のチャレンジを出さない、MR3 のテストの一覧。ADR-0019 の Amendment M2 の 1 |
| 2 | HIGH | 社員番号だけの自動の結び付けで、属性を書き換えられる人が既存の利用者（管理者を含む）を乗っ取れる | §4: 自動の結び付けは「属性が管理者だけの編集（§13 の条件）」「`email_verified` のメールも一致」「人間で `is_admin = false`」のときだけ。管理者とボットは CLI だけ。不一致は FG-AUTH-0014（`email_mismatch`、`privileged_account`）。§13 に `auto_link` |
| 3 | MEDIUM | リフレッシュの後の継続が `authorize()` を通らない。`sub` の変化、ID トークンがないときが未定義 | §7: `SessionContinue`（`Admission`）と表の行、`sub`・`iss` の一致、ID トークンがないときは最後の判定を絶対の寿命まで保ちログに出す。列 `access_role_seen_at` |
| 4 | MEDIUM | `link-identity` が単一判定点の例外であることが書かれていない | §4 と ADR-0019 の Amendment M2 の 6。CLAUDE.md は MR4 のときにユーザーに確かめる |
| 5 | MEDIUM | セッションの一覧に失効の Action、Resource がトークン | §17: `SessionList` を分け、`Resource::Session { owner }` と allow / deny の行 |
| 6 | MEDIUM | Radix の部品が `<style>` を差し込み、CSP の `style-src 'self'` とぶつかる | ADR-0022 §3a（部品を絞り、`<dialog>` に置き換える。nonce は殻の同じバイトを崩すので採らない） |
| 7 | MEDIUM | 自前の provider の `kty` と `alg` の対応、鍵の誤りの扱い | §9: 組の固定、許可リスト、鍵の誤りは FG-AUTH-0012 で panic にしない、MR4 のテスト |
| 8 | LOW | `ambiguous` の Cookie の定義 | §10: `__Host-gstn_session` の名前だけ |
| 9 | LOW | バックチャネルのログアウトが別の IdP の行に触れうる | §8: `oidc_issuer = iss` の行に限る |
| 10 | LOW | ログアウトで ID トークン（`id_token_hint` の入った URL）が JS に渡る | §8: `POST /-/auth/logout`（CSRF あり）と 303。ADR-0015 の Amendment M2 の表、ADR-0022 の `form-action` |
| 11 | LOW | 1 つの鍵を 3 つの用途に使う | §7: 用途ごとに HKDF で鍵を導く |

### 実装で決めた点（2026-11-01、M2 MR3 `00c1f07` の実装とレビュー）

| # | 重さ | 内容 | 変えたところ |
|---|---|---|---|
| 12 | LOW（セキュリティのレビュー） | §6 の 2「Bearer 以外はすべて CSRF のトークンの対象」を文字どおりに当てると、git の Smart HTTP の POST（`git-receive-pack`・`git-upload-pack`、Basic で認証）が通らない。git はトークンを持たない | **git の Smart HTTP は §6 の 1（fetch metadata / `Origin` の検査）だけを掛け、2（トークン）は掛けない**。安全な理由: (a) ブラウザが別のサイトから送る POST には `Origin`（と fetch metadata）が必ず付き、1 で `origin_mismatch` / `fetch_site` になる。(b) git の POST の本文は `Content-Type: application/x-git-receive-pack-request`（`…-upload-pack-request`）で、CORS の「単純な要求」に当たらないので、別のサイトのページはプリフライトなしに送れず、GitStation はプリフライトに許可を返さない。フォームの送信（単純な要求）では git の pkt-line の本文を正しく作れない。(c) Smart HTTP は Cookie を見ない（§10）ので、ブラウザが自動で付ける資格情報は覚えた Basic だけで、それも (a)(b) で止まる。raw・archive の Basic の状態を変える要求は `token_missing`（そういうルートは今ない）。実装は forge-web `auth.rs`・`csrf.rs` |
| 13 | MEDIUM（DB のレビュー） | 失効したセッションに暗号化した IdP のトークンが残る。期限切れの行が部分インデックスに残る | 失効（`revoke`・`revoke_all`・無効化）で `refresh_token_enc`・`id_token_enc` を NULL にする。無効化と一括の失効は期限切れの行も失効させる。期限から 30 日の掃除のジョブは後の MR（MR3 の引き継ぎ §5） |
| 14 | LOW（DB のレビュー） | `oidc_sid` だけがある行、失効の取り消し | マイグレーション `20261103100100`（追記）: `CHECK (oidc_sid IS NULL OR oidc_issuer IS NOT NULL)`、失効は最終（`revoked_at`・`revoked_reason` は一度決まったら変わらない。トリガーのガード、XF001 → FG-DB-0009） |

### 実装で決めた点（2026-11-01、M2 MR4 `feat/auth-oidc-login` の実装）

| # | 重さ | 内容 | 変えたところ |
|---|---|---|---|
| 15 | MEDIUM | §4 の順のままだと、ロールのない人の結び付けの衝突が FG-AUTH-0014（warn）になり、拒否のはずの人が警告を出す | **入場の判定（`SessionCreate`、`Resource::Admission`）を結び付けの衝突の確認より先に行う**。社員番号の利用者の状態で判定し、新規は `New`。forge-db `identities::login_decided` |
| 16 | LOW | §4 の 4 では、社員番号が一致した相手がボット・サービスアカウントのとき `privileged_account` | 15 の順のため、ボット・サービスアカウントは入場で FG-AUTH-0013 `not_human`。管理者は今のまま FG-AUTH-0014 `privileged_account` |
| 17 | LOW | `auto_link=false` で社員番号が既存の利用者のときが未定義（MR1 の引き継ぎの LOW） | FG-AUTH-0014 `auto_link_disabled` |
| 18 | LOW | FG-AUTH-0014 / 0015 の `reason` の不足 | 0014 に `employee_number_taken`・`claim_invalid`（ログイン）、`subject_linked`・`already_linked`（CLI）。0015 に `body`・`request`・`issuer_mismatch` |
| 19 | LOW | 監査の actor が未定義 | 結び付け・作成は `Anonymous`、前のセッションの失効と新しいセッションは `User(結んだ利用者)` |
| 20 | LOW | `link-identity` で既に他の利用者に結んだ ID | 結び直しはしない（`forge_app` に DELETE がない）。FG-AUTH-0014 `subject_linked` |
| 21 | LOW | `auth.oidc.issuer` の https の信頼の起点 | https の issuer は `auth.oidc.ca_file` が必須（公開 CA は使わない）。http はループバックだけ（開発） |
| 22 | LOW | `SessionCreate` はルートの外（コールバックの変更の中）で判定する | `app::PLANNED` ではなく新しい `app::DECIDED_IN_ROUTE` と `routes.generated.json` の `decided_in`。エージェントモデルの `authz-coverage` のゲートが `decided_in` を知る必要がある（別のリポジトリの後の作業） |
| 23 | LOW | ログインの開始の制限の値 | 固定（ピアごと、IPv6 は /64、20 回 / 60 秒、`Retry-After`）。設定にしない |
| 24 | LOW | `forge doctor` の `auth.oidc` が DB に依存すると、DB の障害で IdP の確認ができない | `forge_oidc::check_provider`（DB もセッションの鍵も使わない）。時計のずれは discovery の応答の `Date` から、60 秒超で warn |
| 25 | MEDIUM（レビュー） | トークンのエンドポイントがクライアント自体を断る（`invalid_client`・`unauthorized_client`・`invalid_request`）と、誰もログインできないのに info の FG-AUTH-0011 になる | **FG-AUTH-0015 `call=token reason=client_rejected`（alert）**。FG-SYS-0002 ではなく 0015 にした理由: 起動時の設定の検査ではなく実行中の IdP との呼び出しの失敗で、利用者への文言（今はログインできない）と Runbook `keycloak-unreachable` の手順（IdP 側のクライアントの設定を合わせる）が合う。`invalid_grant` などは今のまま 0011 `code_rejected` |
| 26 | MEDIUM（レビュー） | JWKS のキャッシュがロックを持ったまま取得を待ち（最長 5 秒）、失敗は 60 秒の制限に数えない | 状態のロックは読み書きの間だけ。取得は 1 本ずつ（single flight）で、待っていた呼び出しは前の取得の結果を使う。**失敗も含めすべての試行が 60 秒の制限に入る**（最初の取得も）。60 秒以内に失敗していて使える鍵がなければ FG-AUTH-0015 `call=jwks reason=backoff`（呼び出しなし）。復旧からログインが戻るまで最長 60 秒 |
| 27 | MEDIUM（レビュー） | コールバックに回数の制限がない。満杯の制限の表が全員を断る。毒された表が黙って断る | コールバックもピアごとに 20 回 / 60 秒（開始とは別に数える、`route=callback`）。満杯のときは最も古いピアを追い出す。毒された表は FG-SYS-0001 `reason=login_limiter_poisoned` を 1 回ログに出して断る |
| 28 | LOW（レビュー） | 時計が 1970 年より前だと 0 秒として扱い、期限の検査が通る | FG-SYS-0001 `reason=clock_before_epoch` |

### 実装で決めた点（2026-11-01、M2 MR5 `feat/auth-oidc-logout-refresh` の実装）

| # | 重さ | 内容 | 変えたところ |
|---|---|---|---|
| 29 | MEDIUM | §7 の「ID トークンが返らないときは最後の判定を絶対の寿命まで保つ」だと、ロールを外された人がリフレッシュのたびに ID トークンのない応答を受けるかぎり、12 時間残る | **ID トークンのない応答は 3 回続けてまで**受け入れる（ロールは前回の値）。4 回目でセッションを `reason=idp_revoked` で失効させる（fail closed、ログ `forge.auth.session_refresh_revoked why=id_token_missing`）。ID トークンのある応答で数を 0 に戻す。列 `web_sessions.refresh_without_id_token`（マイグレーション `20261104100000`、追記、監査しない） |
| 30 | LOW | §8 の「セッションがない・期限切れのログアウトも 303 でホーム」は、`SessionLogout` を匿名に許すことになり、権限の表（匿名は deny）と合わない | 権限の表を優先し、セッションのないログアウトは今のとおり FG-AUTH-0001（401、Cookie を消す）。画面はセッションがあるときだけログアウトのボタンを出す（MR9）。`auth.oidc` のないサーバーでのログアウトは 503 FG-AUTH-0018（セッションは失効させない） |
| 31 | LOW | `SessionContinue` はルートの中ではなく、Cookie で認証するすべてのルートの認証の中（`forge_oidc::RefreshingSessions`）で判定する | `app::DECIDED_IN_ROUTE` に `(SessionContinue, /api/v1/session)` を足した（画面が最初に読むルートを代表にする）。エージェントモデルの `authz-coverage` のゲートは `decided_in` を読む（MR4 の 22 と同じ後の作業） |

ほかの細目（ADR の範囲内）: リフレッシュの呼び出しのログの `call` は `refresh`（FG-AUTH-0015、warn）。`invalid_grant` 以外の 400 / 401
（`invalid_client` など）はクライアントの問題として `client_rejected` で続行する。リフレッシュトークンが復号できない（鍵の kid を消した）
ときは FG-DB-0019 を出して `idp_revoked` で失効させる。ログアウトの `csrf` はフォームの本文（4 KiB まで）から `X-GitStation-CSRF` に
移して、ほかのルートと同じ 1 つの CSRF の検査を通す。バックチャネルの `jti` は 10 分・1 万件まで覚え、満杯は `replay_table_full` で断る
（古いものを追い出すと再送を通すため）。失効の書き込みが失敗した `jti` は忘れる（Keycloak の再送を `replayed` にしない）。

### MR5 のレビューで変えた点（2026-11-01、`b04cc5f` のレビュー: rust HIGH 1、ほか MEDIUM / LOW）

| # | 重さ | 内容 | 変えたところ |
|---|---|---|---|
| 32 | MEDIUM（authz）・**見送りの明記** | `SessionContinue` を通らない道（IdP に届かない、JWKS が取れない、ほかの要求が権利を持つ）と、ID トークンのない応答で `access_role = true` と決め打ちしている | **列を足さずに受け入れる**。生きているセッションの「最後に確かめたロール」は作りから常に「あり」: セッションは `SessionCreate`（ロールあり）でだけ発行され、ロールのない ID トークンを見たリフレッシュはその場で失効させる。保存しても常に true の列になる。届かない道で判定しないのは §7 の決定どおり（入力が新しくない。利用者の無効化は §5 の照合が毎回見る）。ID トークンのない応答は 29 の 3 回まで。誤解を招いたコードのコメントを直した |
| 33 | HIGH（rust）・MEDIUM | バックチャネルのログアウトで、`jti` を覚えた後・失効の前に要求が切れる（IdP の切断・時間切れ）と、何も失効せず Keycloak の再送が `replayed` になる。リフレッシュも、トークンのエンドポイントの答えの後・保存の前に切れると、回転したリフレッシュトークンを失い次が `invalid_grant` になる | どちらも**切り離したタスク**（`tokio::spawn`）で走らせて待つ（`Oidc::backchannel_logout` / `refresh_check` は `self: &Arc<Self>`）。要求が切れてもタスクは最後まで行う。タスクの panic は FG-SYS-0001（`backchannel_task_failed` / `refresh_task_failed`） |
| 34 | MEDIUM（rust、authz、DB） | (a) ログアウトで失効の後に URL の組み立てが失敗するとエラーになり Cookie が残る。(b) 内側の認証が `SessionContinue` の前に無操作の期限を延ばす。(c) バックチャネルの対象を 1 つの OR の文で引くと汎用の計画で部分インデックスを使えない。(d) `LIMIT 1000` の残り | (a) 失効の後はホームへの 303 に落とし、Cookie は必ず消す（warn）。(b) `SessionStore::deferring_touch_to_refresh_check`（`TouchPolicy::AfterRefreshCheck`）: 確認が due のセッションは触らず、`RefreshingSessions` が `Continue` の後に `sessions::touch_session`。`forge serve` は `auth.oidc` のときだけこの方針。(c) `sid` と `sub` で文を分け、それぞれ `web_sessions_oidc_sid` / `_sub` を使う。(d) 1000 件ずつ、なくなるまで繰り返す |
| 35 | LOW | `sid` と `sub` の両方があるとき | `sub` も一致する行だけを失効させ、違う行の数を warn `forge.auth.backchannel_logout_subject_mismatch` に出す |

見送り（LOW）: ログアウトのトークンの JOSE の `typ`（`logout+jwt`）は見ない（Keycloak の版により値が違いうる。`events` と `nonce` なしで
ID トークンとの取り違えは防げる）。バックチャネルのエンドポイントのピアごとの回数の制限は入れない（Keycloak は管理者の一括ログアウトで
セッションの数だけ送る。有効な署名のトークンなしには何も失効しないので、探りの費用は JWT の検証 1 回）。

### 実装で決めた点（2026-11-01、M2 MR6 `feat/web-ui-support-api` の実装）

| # | 重さ | 内容 | 変えたところ |
|---|---|---|---|
| 36 | MEDIUM | §17 の `Resource::Session { owner }` で 1 つの Action を利用者のルートと管理のルートに使うと、利用者のルートで管理者が他人のセッションを消せ、トークンがセッションの有無を知れる | **Action を分けた**: 利用者のルートは `SessionList` / `SessionRevoke`（**セッションだけ**: `is_session_only`、トークンは調べる前に FG-AUTH-0002 `session_required`。他人のセッションは管理者も FG-REPO-0005 `foreign_session`）、管理のルートは新しい `AdminSessionList` / `AdminSessionRevoke`（管理者の権利、トークンは `admin` スコープ、失効はエージェントを拒否）。Resource は `Session { owner }` のまま（MR6 レビューで `route` の欄をやめた） |
| 37 | LOW | 利用者のルートで消すセッションを数字の id で指すと、一覧に内部の id が出る | `DELETE /api/v1/user/sessions/{public_id}`（16 桁の 16 進、形が違えば FG-WEB-0006 `param=public_id`）。一覧は `public_id`・作成・最後の操作・2 つの期限・`oidc`・`current` だけ（最大 100 件、`truncated`） |
| 38 | LOW | 利用者のルートで、トークンの呼び出し元が「ない `public_id`」と「ある `public_id`」で違う答えを受ける（MR6 のレビュー MEDIUM） | 36 のとおりセッションだけにしたので、トークンはどの id でも同じ 403（HTTP のテストで本文を比べる）。権限の表に `Absent` の行 |
| 39 | LOW | 管理者の一括の失効と一覧のルートで、存在しない利用者 | 一括の失効は `sessions::revoke_all` の FG-REPO-0005。一覧は空の一覧（行を読まない） |
| 40 | LOW | 古い行の掃除（MR3 の引き継ぎ §4b の宿題） | `forge worker` のタスク `session_purge`（`web.session_purge_interval_secs`、既定 3600、60〜86 400）。失効か絶対の期限から **30 日** を過ぎた行を 1 回の変更で最大 500 行、id の順、`FOR UPDATE SKIP LOCKED`。持ち主ごとに監査 `session.purged`（`{"user_id","purged_sessions"}`、actor `system`、最初の行が変更の行、残りは `ChangeRecord.affected`）。満杯のバッチの後はすぐもう 1 回。マイグレーション `20261105100000`（追記）で `forge_app` に DELETE、ガード `forge.web_sessions_purge_guard()` / トリガー `web_sessions_purge_only`（ALWAYS、XF001 → FG-DB-0009）が 30 日より新しい行の DELETE をどのロールでも拒む。doctor の期待値と `tables.toml` に登録 |
| 41 | HIGH（MR6 のレビュー） | 利用者のルートの `DELETE /api/v1/user/tokens/{id}` で、管理者（`admin` スコープのエージェントのトークンを含む）が他人のトークンを失効できた | `TokenRevoke` は持ち主だけ。他人のトークンは管理者も FG-REPO-0005（ないトークンと同じ本文）。管理者が他人のトークンを失効するルート（`/api/v1/admin/users/{id}/tokens/…`、`people_only`）は**見送り**（それまでは無効化か CLI `forge admin token revoke`） |
| 42 | LOW（MR6 のレビュー） | 管理者が HTTP で自分を無効にできた。利用者の検索に回数の制限がない | 自分の無効化は FG-AUTH-0009 `self_disable`（CLI が経路）。検索は利用者ごとに 120 回 / 60 秒（FG-WEB-0010 `route=user_search`）。`prefix=true` は path の検査と scope の判定の後に数える。掃除の条件に部分インデックス（マイグレーション `20261105100100`） |

## Amendment（proposed、2026-11-09、ADR-0028）— 文書の承認の直前の再確認

ADR-0028 §3（proposed）: 承認のフェーズのあるリポジトリの文書の承認の直前に、直近 5 分以内の Keycloak の認証でなければ再ログインさせる
（OIDC の `max_age`、ID トークンの `auth_time`）。トークンによる文書の承認は拒否する。ADR-0028 が accepted になったときに有効になる。

## Amendment（accepted、2026-11-17）— PFS の Keycloak（claim はアクセストークンにだけ）

**背景。** 主な IdP は PFS の Keycloak（realm `iotpf`、Keycloak 26.5.5、この PC の issuer は `http://localhost:18180/realms/iotpf`）。
人の claim（`name`、`email`、`locale`、`staff_id`、`plant_code`、`plants`、`org_units`、`positions`、`position_rank`）と
`resource_access.<client_id>.roles` は、クライアントスコープ `iotpf-identity` が**アクセストークンにだけ**入れる。ID トークンは
素のまま（`sub`、`sid`、`nonce`、`aud`、`azp` だけ）。`preferred_username` は `basic` から来る。groups、`email_verified`、
バックチャネルのログアウトはない。GitStation のクライアント `gitstation` は confidential、認可コード + PKCE S256、
既定のスコープ `[basic, iotpf-identity]`、`fullScopeAllowed: false`、入場のクライアントロール `access`（PFS のセッションが MR で
足す。GitStation はクライアントを作らない）。§4・§9 は claim が ID トークンにある前提だった。

**決定。**

1. 設定 `auth.oidc.claims_source = "id_token" | "access_token"`（既定 `id_token`: 今までの振る舞いのまま）。
2. `access_token` のとき、コールバックでは §9 どおりに ID トークンを確かめ（`sub`、`nonce`、`sid` はここから）、続けて
   トークンのエンドポイントの `access_token` を JWT として確かめる: discovery の JWKS、`auth.oidc.signing_algs` と同じ方式と
   kty の組、`iss` = `auth.oidc.issuer`、`exp` 必須・`nbf`・`iat`（60 秒のずれ）、`azp` 必須で `client_id` と同じ、`aud` は
   Keycloak の流儀で確かめない（ない・`account`・ほかのクライアントの並びのどれでもよい。文字列か文字列の並びでなければ拒否）、
   `typ` は必須で `Bearer`（Keycloak の ID トークンは同じ鍵で `typ: ID`。レビューで必須に）、`sub` 必須で ID トークンの `sub` と同じ。人の claim と
   ロールはそこから読む。失敗はすべて新しい **FG-AUTH-0025 AccessTokenInvalid**（warn、401、`reason` つき。ID トークンの失敗は
   先に確かめるので FG-AUTH-0012 のまま）。応答に `access_token` がないのは FG-AUTH-0015 `reason=invalid_json detail=access_token`。
   トークンも claim もログに出さず、アクセストークンは保存しない。
3. 5 分ごとのリフレッシュの確認（§7）でも、ロールはリフレッシュで来たアクセストークンから読む（同じ規則、`sub` と issuer は
   セッションのものと同じ）。確かめられない・`sub` が違う・ロールがない・来ないは失効（`why=access_token_invalid` /
   `access_token_missing` / `session_continue_denied`）。JWKS に届かないときだけ続行（§7 と同じ）。ID トークンが来れば §7 どおりに
   確かめて保存する（ログアウトの `id_token_hint`）。来なくても数えない（ロールの確認に ID トークンを使わないため）。
4. 社員番号は `auth.oidc.employee_number_claim = "staff_id"`。結び付け（§4）は `access_token` のとき
   `forge_db::identities::LinkRules::EmployeeNumberOnly` になる:
   - `email_verified` を求めない（PFS は送らない）。社員番号の利用者への自動の結び付けは **社員番号だけ**で決め、e-mail の一致を
     見ない（§4 の「確認済みで一致する e-mail と一緒のときだけ」はこのモードでは外す。社員番号は PFS の管理者だけが書ける属性で、
     共通のキー）。e-mail だけで結ぶことは今までどおりない。管理者・無効・bot・`auto_link = false`・別の subject に結び付け済みの
     拒否は今までどおり。
   - **大文字と小文字を区別せずに比べる**（PFS の `staff_id` は大文字）: `upper(employee_number) = upper($1)`。値は
     **送られたとおりに**保存し（下のレビューの表: `[A-Za-z0-9_-]{1,32}` だけ）、正規化はしない（既存の行を書き換えないため）。一意の索引は大小を区別するので、大小だけ違う
     2 行が当たれば FG-AUTH-0014 `employee_number_ambiguous` で拒否し、推測しない。この比較は索引を使わないが、結び付け済みの
     ログインは `(issuer, subject)` で先に決まり、比較は最初のログインだけで起きる（利用者の数は社内の人数）。
   - 新しい利用者の username は **`staff_id` の小文字**（`preferred_username` には頼らない。あってもなくてもよい）、表示名は
     `name`。e-mail は確認済みでなくてよいが、新しい利用者には要る（forge.users の規則: 人には e-mail。ないと `email_missing`、重複は `email_taken`）。
5. issuer の http: loopback（`localhost`、`127.0.0.1`、`[::1]`）だけ今までどおり許す。それ以外の http は
   FG-SYS-0002 `reason=insecure_http` で起動しない。試験の IdP のためだけに `auth.oidc.allow_insecure_issuer = true` で許せる
   （既定 false。本番では使わない。トークンが平文で流れる）。Linux のサーバーの issuer はそのサーバーの PFS の `.env` から取る。
6. バックチャネルのログアウトがなくてもログインは動く（§8 のルートは呼ばれないだけ）。切った人は §7 の確認で最長 5 分で切れる。
   無操作・絶対の寿命（`web.session_idle_secs` / `web.session_absolute_secs`）は変えない。

**レビューで変えた点（2026-11-17、セキュリティのレビュー WARN: MEDIUM 2、LOW 2）。**

| 重さ | 指摘 | 決定 |
|---|---|---|
| MEDIUM | `staff_id` だけの結び付けで乗っ取り | `EmployeeNumberOnly` では、**どの issuer であれ** OIDC の結び付けを持つ利用者には結び付けない（`employee_number_linked`）。管理者には結び付けない（今までどおり）。`auth.oidc.link_auth_sources`（既定 `local,ldap`）にない `auth_source` は `auth_source_not_linkable`。PFS の realm で `staff_id` は admin だけが書けることが前提（runbook oidc-login の「PFS Keycloak」に確かめ方。`forge doctor` の `auth.oidc` の行に注意書き） |
| MEDIUM | `typ` が任意 | アクセストークンの `typ` は**必須**で `Bearer`（Keycloak は必ず付ける）。ない・違うは FG-AUTH-0025（`missing_claim claim=typ` / `typ`） |
| LOW | 大小の比較が ASCII 以外に及ぶ | `staff_id` は `[A-Za-z0-9_-]{1,32}` だけ（FG-AUTH-0014 `claim_invalid detail=employee_number_format`）。前後の空白も拒否（もう除かない） |
| LOW | 「Keycloak に届かない、続ける」に上限がない | ロールの最後の確認（`access_role_seen_at`。アクセストークンのモードでは確かめたリフレッシュのたびに更新）から **30 分**を過ぎたら、届かない確認で失効（FG-AUTH-0015 `call=refresh reason=unconfirmed_too_long`、`why=idp_unreachable_too_long`）。両方のモードに効く |

**結果。** `id_token` の振る舞いは変わらない（既存のテストのまま）。PFS の形は forge-oidc の `tests/pfs.rs`（モックの
`authorize_pfs`: 素の ID トークンと署名したアクセストークン）と forge-db の
`employee_number_only_links_without_the_case_or_a_verified_email` で確かめる。運用は runbook `oidc-login` の「PFS Keycloak」。

**見送り。** 開発用の Keycloak（`ops/dev/compose.yml`、版は 26.5.5 に合わせた）の realm は claim を ID トークンに入れたまま。
PFS と同じ形（`basic` + `iotpf-identity`）の realm は後で足す。`forge doctor` が `allow_insecure_issuer = true` を warn に出すのも後で。

## Amendment（accepted、2026-11-20）— 組織の claim の写し

**背景。** PFS の Keycloak（realm `iotpf`、スコープ `iotpf-identity`）はアクセストークンに組織の claim を入れる:
`org_units`（複数値。各値は `"{\"code\":\"…\",\"primary\":true}"` という **JSON の文字列**）、`positions`（複数値の文字列）、
`position_rank`（数か数の文字列 1 つ）、`plants`（複数値）、`plant_code`（1 つ）。これまで GitStation は読んでいなかった
（試験の fixture の `{"code","name"}` のオブジェクトは実物と違う形だった。実物の形に直した）。

**決定（Phase 1: 写しと表示だけ）。**

1. **ログインの時の写し。** `claims_source = access_token` のとき、コールバックと確かめたリフレッシュ（§7、5 分ごと）のたびに、
   確かめたアクセストークンの組織の claim を読み、`forge.user_org_profiles`（マイグレーション `20261230100000`、1 人 1 行、
   監査対象。`confirmed_at` と `invalid_since` は監査しない列）に写す。ID トークンのモードでは読まない。
   - PFS の registry と同じ規則で厳しく確かめる（forge-oidc `org_claims`）: 部署コード `^[A-Z0-9][A-Z0-9_-]{0,19}$`、
     役職 `^[a-z][a-z0-9_]{0,63}$`、ランク 0〜999 の整数、工場 `^[A-Z0-9]{1,4}$`、一覧は 64 件まで、主の部署は 1 つまで。
     `org_units` の値は JSON の文字列でもオブジェクトでも受け、素のコードは主でない部署として受ける。主の部署を先頭に並べる。
   - 同じ値（ダイジェストと issuer が同じ）: `confirmed_at` だけ進める。変わった（と最初の写し）: 値を書き、監査
     `user.org_profile_changed`（変わった項目の前後とダイジェスト。6 KiB を超えるときは項目名とダイジェストだけ）。
     プライバシー: 監査の前後には役職・ランク・工場の値も入る。`forge.audit_log` を読めるのはサーバー（`forge_app`）と
     運用のロール（`forge_seq`・`forge_purge`・`forge_maint`）だけで、監査の行を利用者に見せる API はない（読み取りの
     プール `forge_ro` にも権限はない）。監査の行を API や画面で見せるときは、この 3 項目を項目名とダイジェストだけにする。
   - 表の CHECK が forge-oidc と同じ規則を持つ（`forge.org_units_valid`・`forge.codes_match`、IMMUTABLE）。書き込みの
     ロックは写しの行だけ（最初の写しだけ利用者の行）、待ちは `SET LOCAL lock_timeout = 3s` まで。
   - 規則に合わない値は**ログインを止めない**: 前の正しい値を残して `invalid_since` を立て、新しい **FG-AUTH-0028
     OrgClaimsInvalid**（warn、`field` と `reason` = format / too_many / multiple_primary / type。値は出さない）を
     `invalid_since` を立てた 1 回だけログに出す。claim がまったくないのは空の正しい写し。
   - DB への書き込みの失敗もログインとリフレッシュを止めない（ログに 1 回。`confirmed_at` が古いまま残り doctor に見える）。
2. **見せる範囲（既定は控えめ。見直してよい）。** 本人は全部（`GET /api/v1/user/org-profile`、`UserSelfRead`）。
   管理者はだれのものでも（`GET /api/v1/admin/users/{id}/org-profile`、新しい `UserOrgAdminRead`: 管理者の権利、人の資格情報
   だけ。トークンは `read_api` と `admin`。エージェントのトークン・サービスアカウント・bot は拒否）。ほかのサインインした
   利用者には**主の部署コードだけ**（人を選ぶ画面 `GET /api/v1/users?search=` と MR の承認者の一覧
   `primary_org_code`）。役職とランクは本人と管理者だけ。社内で見せてよい範囲が決まれば広げてよい（その時は権限の表を変える）。
3. **画面。** アカウントの設定の「所属」とユーザーメニューに部署（主を先頭に、色だけでなく文字「主」で示す）・役職・工場。
   人を選ぶ画面と MR の承認者の一覧に主の部署コード。
4. **運用。** `forge doctor` の行 `auth.oidc.org_claims`（写しの数、invalid の数、いちばん古い `confirmed_at`）。runbook
   `oidc-login` の「PFS の組織の claim」と「staff_id 未登録」。FG-AUTH-0014 の利用者向けの文言は、社員番号が未登録なら
   PFS の利用者管理の担当に登録を頼むよう案内する（理由ごとの文言は持たない。問い合わせ番号はそのまま）。

**見送り（後の段階）。**

- **Phase 1b — 部署の名前。** コードではなく名前を出すには PFS の組織のマスターを読む必要がある。PFS 側に読み取り専用の
  ロール（`org-reader`）を作ってもらい、GitStation のクライアントに付ける（PFS 側の MR）。それまではコードだけ。
- **Phase 2 — グループの結び付け。** (工場, 部署コード) で GitStation のグループの一員にする。上限のあるロール（Developer まで）、
  写しの最大の古さ（それを過ぎた写しでは結び付けない）、確かめられない・invalid のときは**閉じる**（fail closed）。
  その時は写しが権限に効くので、この ADR を改めて決め、権限の表に行を足す。
- **Phase 3 — 承認の資格。** ADR-0028（文書の承認）が accepted になった後、役職コードで承認できる人を決める。

**結果。** 確かめ方: forge-oidc `org_claims` の単体テスト（形・規則・すべての `reason`）、`tests/pfs.rs` の
`a_pfs_sign_in_and_refresh_snapshot_the_org_claims` と `invalid_org_claims_keep_the_snapshot_and_are_logged_once`、
forge-db `org_profiles` のテスト（監査 1 回、同じ値は `confirmed_at` だけ、invalid の印、読み取り）、権限の表の
`UserOrgAdminRead` の行（allow と deny）。

## Amendment（accepted、2026-11-20）— 平文 HTTP の試験サーバー（`web.allow_insecure_http`）

**背景。** PFS の試験サーバーに GitLab CI/CD で置く GitStation（`ops/gitlab-trial/`）は、TLS なしの
`http://<サーバー>:3306` で開く（Keycloak の `gitstation` クライアントの redirect URI もその形で登録済み）。今までの
`web.base_url` は loopback 以外の http を `insecure_http` で拒否し、§5・§10 のクッキーは `__Host-` で `Secure` なので、
ブラウザは loopback 以外の http のオリジンからは受け取らない（ログインが戻ってこない）。

**決定。**

1. 新しい設定 `web.allow_insecure_http`（既定 false）。true のときだけ、loopback 以外の `http` の `web.base_url` を受け付ける。
   ほかの規則（パス・クエリ・ユーザー情報なし）は変わらない。誤りは今までどおり FG-SYS-0002（新しいコードは無い）。
2. そのような base URL（`BaseUrl::is_plain_http`）のときだけ、`forge serve` は一番外側に `plain_http_cookies` の
   ミドルウェアを入れる: 応答の `__Host-gstn_session` / `__Host-gstn_oidc` の `Set-Cookie` を、base URL のポートを入れた
   `gstn_<port>_session` / `gstn_<port>_oidc` に替えて `Secure` を外し（`HttpOnly`・`SameSite=Lax`・`Path=/` は残す）、
   要求ではその名前を `__Host-` の名前に戻す。要求に来た `__Host-` の同じ名前と、別のポートの名前は資格にしない
   （資格は 1 つの出どころだけ）。forge-web の中はこれまでの名前のまま。ポートを名前に入れるのは、ブラウザがクッキーを
   ポートで分けないため（同じホストの別のポートのアプリ・別の forge と偶然に衝突しない）。
3. https と `http://localhost` 等は今までどおり（ミドルウェアは入らない）。
4. 起動のたびに `forge.serve.plain_http`（WARN）、`forge doctor` の `auth.oidc` は ok の代わりに warn を出す。
5. セッションの固定（fixation）は起きない: コールバックは毎回新しいセッションのトークンを作り、要求に来たセッションは失効させる
   （`forge_oidc::flow` の callback、`sessions::revoke_presented` のあと `sessions::new_token`）。平文 HTTP でも変わらない。

**結果。** 試験サーバーではクッキー・トークン・git のパスワードが平文で流れる。CSRF（§6 の `Origin` の一致）、
SameSite、セッションの寿命は変わらない。**本番では使わない**（runbook `linux-install` は https のまま）。

**残るリスク（試験の間は受け入れる。2026-11-20 のセキュリティのレビュー HIGH、利用者が試験に限って承認）。**
クッキーはホスト単位で、ポートでは分かれない。同じホスト（同じ IP アドレス）で動く別のアプリ（PFS、bankmasalah ほか）は、
意図すれば `gstn_<port>_session` を読み、別の値を植えられる（`__Host-`・`Secure` の守りが無いため）。ポートの入った名前で防げるのは
偶然の衝突だけ。前提は「同じサーバーのアプリは信頼できる」「試験の利用者・データに限る」。本当の対処は、GitStation に専用の
ホスト名を与えるか（別のホスト名のクッキーは共有されない）、TLS にして `web.allow_insecure_http` を外すこと。
試験は `forge-core` の `web_allow_insecure_http_admits_a_plain_http_base_url_only_when_set`、forge-web の
`plain_http_cookies` の単体テストと `plain_http_cookies_are_translated_only_when_enabled`。

## Amendment（accepted、2026-11-24）— 管理者を Keycloak のクライアントロールで付け外しする（§4 と計画 10 §7 Q2 を改める）

**背景。** これまで `forge.users.is_admin` は CLI（`forge admin bootstrap-admin` と承認制の手順）だけで決め、§4 は
「`is_admin` は Keycloak から同期しない」（計画 10 §7 の Q2）としていた。利用者の要望（2026-11-24）は、IoT プラットフォーム
（PFS）のポータルの権限管理で**アプリごとに管理者を付け**、GitStation が Keycloak 経由でそれを読んで管理者の権限と
メニューを出すこと。PFS のポータルはアプリ（Keycloak のクライアント）ごとのクライアントロールを付け外しする（PFS 側の作業）。

**決定。**

1. **設定。** 新しい `auth.oidc.admin_role`（既定は無し = この機能は切。今までどおり CLI だけ）。値はクライアントロールの名前で、
   アクセスのロール（`access_role`）と同じ場所（`claims_source`。PFS では アクセストークンの
   `resource_access.<client_id>.roles`）から読む。`access_role` と同じ名前は FG-SYS-0002（`same_as_access_role`）で拒否する
   （全員が管理者になる誤設定を起動で止める）。試験サーバー（`ops/gitlab-trial/forge.toml`）は `admin_role = "admin"`。
2. **だれが旗を持つか（`users.admin_source`）。** マイグレーション `20270109100000`: `admin_source text NOT NULL DEFAULT 'cli'`
   （`'cli'` / `'oidc'`）、CHECK `admin_source = 'cli' OR is_admin`（`oidc` は管理者のときだけ）、監査の対象（監査の
   トリガーの `UPDATE OF` に足した）。既存の行はすべて `cli`（今の管理者はみな CLI で作った）。
3. **規則（`forge_db::users::sync_idp_admin`）。** サインイン（コールバック）と確かめたリフレッシュ（§7、5 分ごと）のたびに、
   **確かめたトークン**の claim で:
   - ロールあり・管理者でない → 付ける（`is_admin = true`、`admin_source = 'oidc'`）;
   - ロールなし・`admin_source = 'oidc'` の管理者 → 外す（`is_admin = false`、`admin_source = 'cli'`）;
   - それ以外は何もしない（書かない）。**CLI の管理者（`cli`）はロールが無くても外さない**（非常口。break-glass）。
     人間で有効な利用者だけ。bot とサービスアカウントはロールがあっても管理者にならない（DB の CHECK
     `users_service_account_not_admin` も止める）。無効の利用者は触らない。
   - 変わるときは 1 つのトランザクション（`users.admin_set` の勧告ロック → 利用者の行 `FOR UPDATE`。`admin.rs` の順）で
     旗と監査 `user.admin_changed`（`{"from","to","source":"oidc_role"}`、actor は system、要求の `request_id`）を書く。
     ログは info の `forge.auth.admin_role_applied`（`user_id`・`change`・`source`）。
   - サインインではセッションを作る**前**に当てる（最初の画面から管理者のメニューが出る / 出ない）。当てられない（DB の失敗）
     ときはサインインを失敗にする（fail closed）。リフレッシュでは、その要求を DB の失敗にする（§7 の利用者の読み直しと同じ）。
   - ID トークンのモードで ID トークンの無いリフレッシュはロールを読めないので、旗はそのまま（§7 の 32 行目と同じ考え）。
   - 最後の管理者を外すことは拒否しない（決めるのは IdP）。`forge doctor` の `users.administration` が FG-AUTH-0010
     `no_admin` を出し、`forge admin bootstrap-admin` で戻す。
4. **非常口と切り替え。** CLI の管理者は IdP の外にいる。`forge admin user admin-source <user> --source oidc|cli`（新しい
   運用の CLI。監査 `user.admin_source_changed`）で、管理者の旗を IdP のロールに任せる（`oidc`）/ CLI に戻す（`cli`）。
   管理者でない利用者は FG-AUTH-0009 `not_admin`。HTTP からは呼べない（`operator_only` のソースの検査）。
5. **反映の遅れ。** IdP でロールを外してから GitStation の旗が外れるまで: 使っているセッションでは次のリフレッシュの確認
   まで（**最長 5 分**。Keycloak はリフレッシュのたびに今のロールでアクセストークンを作る）。IdP に届かない間は §7 の
   30 分の上限（`MAX_UNCONFIRMED_SECS`）でセッションが終わる。旗は利用者に付くので、同じ人のほかのセッションも同時に変わる。
   バックチャネルのログアウト（§8）のトークンにはロールが無いので旗は変えない（セッションは終わり、次のサインインで当てる）。
   サインインしない人の旗は次のサインインまで残る → 下の 6。
6. **トークン（PAT）は IdP の管理者の権利を持たない。** IdP の旗はサインインとリフレッシュでしか確かめないので:
   - `tokens::authenticate` は `is_admin AND admin_source = 'cli'` だけを旗として渡す（`oidc` の管理者のトークンは
     `admin` スコープがあっても管理者の権利なし）;
   - `admin` スコープのトークンの発行は `admin_source = 'oidc'` の持ち主には FG-AUTH-0008
     `admin_scope_requires_cli_admin`（画面は `admin_from_idp` のとき `admin` スコープを出さない）;
   - `Authorized::reconfirm` は新しく読んだ旗で**権利を増やさない**（`account.is_admin && 認証のときの旗`）。
7. **自動の結び付けの守り（§4、FG-AUTH-0014 `privileged_account`）は変えない。** 自動の結び付けは既存の管理者には
   決してつながない。IdP のロールで管理者になるのは、もう結び付いた（またはサインインで新しく作った）人だけ。
8. **画面とメニュー。** 画面の管理者のメニュー（ユーザーメニューの「管理」、設定の管理者のタブ、サイドバーの
   「グループを追加」）は今までどおり `GET /api/v1/session` の `is_admin` で出す。セッションは要求ごとに利用者の行を読むので、
   付け外しは次の要求から効く。`SessionUser` に `admin_from_idp`（表示だけ。権限の入力ではない）。PFS のポータルの `menu`
   ウィジェットは、管理者には最後に「管理者の設定」（`/-/admin`、SPA が本人の `/{username}/-/settings?tab=admin` へ送る）を
   足す。決めるのは `forge_auth::portal_admin_menu`: ウィジェットの証明（`PortalWidgetRead`）から、その人をアカウントの
   旗を持つセッションとして `authorize(UserAdminList, Instance)`。旗は DB の `users.is_admin`（ポータルのトークンの
   claim ではない）。ポータルの資格そのものは今までどおり管理者の権利を持たない。
9. **運用。** `forge doctor` の新しい行 `auth.oidc.admin_role`: on/off、IdP の管理者の数と CLI の管理者の数。off なのに
   `oidc` の管理者が残っていれば warn（もう外れないため）。runbook `oidc-login` の「管理者の付け外し（Keycloak のロール）」。

**検討した案。** (a) 今のまま CLI だけ（要望を満たさない）。(b) ロールで常に同期（CLI の管理者もロールが無ければ外す）:
IdP の誤設定や障害で全員の管理者が消え、GitStation に入れる管理者がいなくなる。(c) **採用**: ロールで付けたものだけ
ロールで外す + CLI の非常口。

**結果。** 確かめ方: forge-db `users::tests::idp_admin`（規則、付け外しの監査 1 行ずつ、同じ答えは書かない、CLI の管理者・
bot・無効の利用者、切り替え、CHECK）、`tokens::tests::request::an_idp_granted_admin_gets_no_admin_token`、forge-auth
`reconfirm_never_grants_an_admin_flag_the_principal_lacked` と `the_admin_menu_follows_the_account_flag_and_grants_nothing`、
forge-oidc `tests/pfs.rs` の `the_admin_role_grants_at_sign_in_and_a_refresh_without_it_revokes` と
`a_cli_admin_keeps_the_flag_and_the_role_is_ignored_when_off`、forge-web `portal_widget_routes` のメニュー、
forge-core の設定のテスト。新しいエラーコードは無い（FG-AUTH-0008・0009 の理由を足した）。

**レビューで変えた点（2026-11-24、BLOCK: HIGH 1・MEDIUM 4・LOW 2）。**

| # | 重さ | 指摘 | 変えたこと |
|---|---|---|---|
| 1 | HIGH | セッションの外の立場（webhook の持ち主、通知の受け手、取り消しの下書きの作者、ランナーの登録者）が生の `users.is_admin` を読み、IdP を確かめないので、サインインしない元管理者が管理者のまま残る | **セッションの外の管理者の旗は CLI の旗だけ**: `AdminSource::standing_admin`（SQL では `is_admin AND admin_source = 'cli'`）。`tokens::authenticate`・`webhooks::material_on`・`notify::recipient`・`reverts::account_facts`・`users::is_active_human_admin` がこれで読む。さらに、IdP がセッションを終えた（`IdpRevoked`: `invalid_grant`、ロールが無い、確かめられない時間が 30 分を超えた ほか）ときは、そのロールで付けた旗も外す（CLI の旗は残す。外せなかったときはログに 1 回、セッションは終わる） |
| 2 | MEDIUM | ID トークンの無いリフレッシュと IdP に届かない間の猶予で、確かめていない管理者の権利が続く | **セッションが IdP の旗で管理者の権利を持つのは、ロールを確かめてから `ADMIN_CONFIRM_SECS`（330 秒 = 5 分の確認の間隔 + 30 秒）の間だけ**（`web_sessions.access_role_seen_at`）。過ぎたら旗はそのままで、そのセッションは管理者の権利なし（画面の管理者のメニューも出ない）。確認で確かめられれば同じ要求から戻る（`RefreshingSessions` が確認のあとに読み直す）。リフレッシュトークンの無いセッションは確かめられないので IdP の管理者の権利を持たない |
| 3 | MEDIUM | 復元の再付与（`regrant_admin`）が `admin_source = 'cli'` にして、IdP の管理者を非常口の管理者に変える | 旗を外すときに元の出どころを監査の行に残し（`oidc_user_ids`、利用者ごとの `admin_source`）、再付与は同じ出どころで戻す |
| 4 | MEDIUM | `refresh_checked_at` を進めてからロールを当てるので、DB の失敗で外すのが 300 秒遅れる | ロールを当ててから確認を保存する。当てられなければ `access_role_seen_at` が古いままなので、上の 2 で 330 秒以内に権利が落ちる |
| 5 | MEDIUM | 権限の表に行が無い | `TokenAdminScopeCli`（許可）/ `TokenAdminScopeIdp`（拒否）を `standing_admin` で作り `UserAdminList` の行に、ポータルの `Case::Admin` / `Case::Ok` の `PortalWidgetRead`・`UserAdminList` の行と、メニューのリンクの判定の試験。`Credential::Token` の主体を forge-web の認証の外で作るとソースの検査（`only_forge_web_builds_token_principals_from_the_authenticator`）が落ちる |
| 6 | LOW | 書き込みの中の再確認でトークンが旗を読み直す | `reconfirm` は旗を増やさない（`account.is_admin && 認証のときの旗`）ので、トークンの主体は CLI の旗より強くならない（変更なし、試験あり） |
| 7 | LOW | 古いコールバックがロールを外したあとで付け直す | 変えない: コールバックはその場でコードをトークンに替える（そのときの今のロール）。競合はミリ秒の幅で、次の確認（5 分）で正される |

**残る幅。** IdP でロールを外してから: 使っているセッションでは次の確認まで最長 5 分（確認できなければ 330 秒で権利が落ちる）。サインインしない人の旗は残るが、セッションの外ではどこでも数えない。

**再レビューで変えた点（2026-11-24、BLOCK: HIGH 1・MEDIUM 2・LOW 2）。**

- HIGH: 予定のパイプライン（`forge-pipelines` `owner_decision`）は持ち主の CLI の旗だけで決める。`forge_db::access::Account`
  に `standing_admin`（`is_admin AND admin_source = 'cli'`）を足した（`lock_account` が読む）。
- MEDIUM: マージとマージの列のジョブ（`job_principal`）も `standing_admin` で主体を作る（要求のセッションはもう無い）。
- MEDIUM: 最後の管理者のガード（`users::disable`）、`bootstrap-admin` の「管理者がいる」、復元の `active_admins` は
  **CLI の管理者（非常口）だけ**を数える。IdP の管理者だけが残る forge では `bootstrap-admin` で非常口を作れ、
  IdP の管理者を `Promote` すると `cli` になる。`forge doctor` の `auth.oidc.admin_role` は CLI の管理者が 0 なら warn。
- LOW: 墓標の解放（`forge-hosting` `moves`）は新しい旗を主体の管理者の権利と AND する。ポータルのメニューの管理者の
  リンクは、IdP の旗ならポータルの確かめたトークンにまだロールがあるときだけ（`menu_admin`）。
- 生の `users.is_admin` を読む残りは、要求の中で `reconfirm` に渡すもの（権利を増やさない）、自動の結び付けの
  `privileged_account`（どの管理者も止める、より厳しい側）、表示（管理者の一覧、doctor の件数）、旗を書く処理だけ。

**三度目のレビューで変えた点（2026-11-24、MEDIUM 1・LOW 2）。**

- MEDIUM: セッションが IdP の旗で管理者の権利を持つ確認は、アクセスのロールの `access_role_seen_at` ではなく、新しい
  `web_sessions.admin_role_seen_at`（マイグレーション `20270109100100`、監査しない列）で数える。サインインと確認で、
  `auth.oidc.admin_role` が設定され、確かめたトークンがそのロールを持つときだけ進む。設定を外すと進まないので、
  `oidc` の旗はどのセッションでも（新しいサインインではすぐ、既存のセッションでは 330 秒以内に）権利にならない。
- LOW: `forge admin user admin-source --source oidc` は、CLI の管理者が 0 人になるなら FG-AUTH-0009 `last_admin`。
- LOW: `forge doctor` の `users.administration`（FG-AUTH-0010 `no_admin`）は CLI の管理者だけを数える。

## Amendment（accepted、2026-12-02）— PFS のポータルで許可された人を、サインインの前に利用者にする（§4 の「最初のログインで作る」を補う）

**背景。** 利用者は今まで最初のサインイン（§3、§4）でしか作られなかった。そのため、まだ一度もサインインしていない人は
メンバーの追加（`GET /api/v1/users?search=`、画面 `settings/Members.tsx`）の候補に出ない。利用者の要望（2026-12-02）:
「リポジトリにメンバー追加をする時に検索でメンバー候補が出てこないので出すようにしてほしい。メンバーは Soraポータルの
ユーザー管理でチェックされているメンバーです」。利用者の選択: GitStation は Keycloak の管理 API を直接読まず、PFS の
identity-api の新しいエンドポイント（PFS 側で並行して作る）を読む。

**決定。**

1. **読む先（PFS の契約）。** `GET {auth.directory.members_url}/api/v1/apps/{app_code}/members?page=N&pageSize=100`
   （ページは 1 から）、`Authorization: Bearer` は gitstation クライアントの client_credentials のトークン（ポータルの
   ニュース・組織の台帳と同じ `ServiceTokens`、同じシークレット）。答えは identity-api の `ok()` の封筒
   `{success: true, data: {items: [{sub, username, displayName, email|null, staffId|null, enabled}]}, error: null,
   meta: {total, page, pageSize}}`。すべてのページのすべての項目を確かめてから書く（`forge_integ::portal_members`）。
   1 ページでも失敗すれば何も書かない。上限は 20 000 人。
2. **設定 `[auth.directory]`（既定は切）。** `enabled`、`members_url`（identity-api の基底。https、または
   ループバックの http、または `allow_insecure_http = true` のときだけ LAN の http — `auth.oidc.allow_insecure_issuer`
   と同じ考え）、`ca_file`（https に必須、http には不可）、`app_code`（既定は `auth.oidc.client_id`）、`interval_secs`
   （既定 600、60〜86 400）、`timeout_ms`（既定 5 000、500〜30 000）。`enabled` には `auth.oidc` と
   `claims_source = access_token` が要る（FG-SYS-0002 `needs_auth_oidc` / `needs_access_token_claims`）: 結び付けは
   社員番号だけ（下の 3）なので、サインインも同じ規則でなければならない。
3. **結び付けの規則はサインインと同じ（`forge_db::identities::directory::provision`）。** 一覧の 1 人ずつ、1 つの変更で:
   - `(issuer, sub)` が結び付いている → その利用者。`enabled` で人間の有効な利用者なら、表示名だけポータルに合わせる
     （監査 `user.display_name_synced`、`{"source":"directory"}`。名前そのものは書かない）。
   - 結び付いていない・`enabled = false` → 何もしない（`not_enabled` に数える）。切られた人は作らない。
   - それ以外 → サインインの `login_steps`（`EmployeeNumberOnly`、`auth.oidc.auto_link` と `link_auth_sources` も同じ）:
     社員番号だけで既存の利用者に結ぶ（メールでは結ばない。管理者、ほかの身元を持つ人、`auth_source` が対象外の人には
     結ばない）か、社員番号を小文字にした名前で新しい人間を作る（**管理者には決してしない**）。監査はサインインと同じ
     `user.created` / `user.identity_linked` で `via = directory`（新しい `IdentityLinkVia::Directory`）、actor は system。
     `user_identities.last_login_at` は NULL のまま（本人がサインインしたときに入る）。
   - 規則が拒んだ人（FG-AUTH-0014 の `reason`。加えて、無効の既存の利用者は `account_disabled`、bot は `not_human`）は
     飛ばして理由ごとに数え、続ける。DB の失敗だけが実行を止める（それまでの人の変更は残る。削除はしない）。
4. **消さない・切らない。** 一覧から消えた人、`enabled = false` になった人の利用者は、この版では無効にも削除にもしない
   （数えてログに出すだけ）。サインインはもともと `access` のロールが無い人を拒む（§4 のアドミッション）。退職などの
   後始末は runbook `user-offboarding` のまま。
5. **最初のサインイン。** 事前に作った人がサインインすると、§4 の手順 1（`(issuer, subject)` が結び付いている）で
   その利用者がそのまま使われる（`Existing`。重複を作らない）。
6. **ワーカーの仕事 `directory_sync`（`forge worker`）。** 起動で 1 回、その後は `interval_secs` ごと。失敗は 30 秒 × 2^n
   （最長は間隔）で再試行し、連続の最初・中身が変わったとき・1 分ごとにだけログに出す（`FG-AUTH-0032`
   `forge.auth.directory_sync_failed`）。書いた回は info の `forge.auth.directory_synced`（件数だけ）。飛ばした人は件数が
   変わったときだけ warn の FG-AUTH-0014（`forge.auth.directory_skipped`、`reasons` は `理由:件数`）。名前・メール・
   社員番号・subject・トークンはログに出さない。
7. **新しいエラーコード FG-AUTH-0032 `DirectorySyncFailed`（warn）。** `reason`: `token`（FG-INT-0024 の `detail`）、
   `connect` / `connect_timeout` / `timeout` / `redirect` / `request`、`status`（`status`。401 / 403 はトークンを捨てる）、
   `invalid_body`（`detail`: envelope・item・field（`field`・`index`）・duplicate・too_many・page_mismatch）、ほかに
   doctor の `never_synced` / `stale`。runbook は `oidc-login` の「ポータルの利用者の事前登録」。
8. **doctor。** 新しい表 `forge.directory_sync_state`（1 行、派生、件数と最後の失敗だけ。マイグレーション
   `20270119143000`）を `forge doctor` の行 `auth.directory` が読む: 切なら skip、成功が一度も無い・間隔の 3 倍より古い
   なら FG-AUTH-0032（`never_synced` / `stale`、最後のエラー付き）、成功のあとに失敗が続いていれば warn、それ以外は
   件数と最後の成功からの秒数。
9. **HTTP の経路は増やさない。** 検索（`UserSearch`）は今までどおり。権限の表の行は変わらない。

**検討した案。** (a) Keycloak の管理 API を GitStation が直接読む（利用者が選ばなかった。管理の資格を GitStation に
置くことになる）。(b) 画面で未登録の人を検索するたびに PFS に問い合わせる（検索のたびに外部の呼び出しと個人データ。
権限の表に経路が増える）。(c) **採用**: ワーカーが定期的に一覧を読み、サインインと同じ規則で事前に作る。

**結果。** 確かめ方: forge-db `identities::directory::tests`（検索に出る・表示名の追従・社員番号での結び付けとメールでは
結ばない・名前の衝突などの飛ばしと件数・切られた人と消えた人は触らない・事前に作った人の最初のサインインが同じ利用者・
状態の行）、forge-integ `portal_members::tests`（項目と封筒の検査、ページ送り、失敗の理由と何も書かないこと）、forge-cli
`worker::directory_sync::tests`（本物の HTTP の代役での 1 回の実行、タイムアウト・500・401 と後退、飛ばしのログは件数が
変わったときだけ）と `doctor::directory::tests`、forge-core の設定のテスト。

**残る幅。** ポータルで許可してから候補に出るまで最長 `interval_secs`（既定 10 分）。PFS の identity-api のエンドポイントが
入るまでは `enabled = false` のまま（試験サーバーの `ops/gitlab-trial/forge.toml` は無効の雛形だけ）。

**レビューで変えた点（2026-12-02、独立レビュー: HIGH 2・MEDIUM 6）。** 上の 2・3・5・6 を次のとおり改める。

| # | 重さ | 指摘 | 変えたこと |
|---|---|---|---|
| 1 | HIGH | 一覧の社員番号は署名が無いのに、それで既存の利用者に `(issuer, sub)` を結び、後のサインインがその結び付きを `Existing` として信じる（別人の取り違え） | 同期は**既存の利用者に決して結ばない**。社員番号を持つ利用者がいれば飛ばす（FG-AUTH-0014 の数え方で `existing_user_signs_in_first`）。その人は今までどおり自分のサインイン（署名されたトークン）で結ばれる。同期が作った身元は `user_identities.directory_unverified = true`（マイグレーション `20270119143100`、監査しない列）。最初のサインインはトークンの社員番号が利用者の社員番号と同じとき（大文字小文字を問わない）だけ受け入れ、`directory_unverified` を外して監査 `user.identity_verified`（`{"issuer","email_updated"}`）を書く。違う・無いときは FG-AUTH-0014 `directory_link_mismatch` で拒み、結び付きは信じない（未確認のまま）。ポータルのウィジェットの照合（`portal_user`）も同じ検査をする（FG-AUTH-0027 `directory_link_mismatch`） |
| 2 | HIGH | LAN の平文 http（`allow_insecure_http`） | `allow_insecure_http` は削除。http はループバックか**ドットの無い 1 語のホスト名**（同じホストの共有の Docker ネットワークのコンテナ名）だけ。ほかは https（`ca_file`）。試験サーバーでは **worker だけ**が外部ネットワーク `iotpf-portal_ui-net` に入り、identity-api のコンテナを `http://identity-api:8080` で読む（BankMasalah と同じ形。`ops/gitlab-trial/compose.yml`、`forge.toml` は `enabled = false` のまま） |
| 3 | MEDIUM | 一覧の中で同じ社員番号が 2 人 | その社員番号の人は全員飛ばす（`staff_id_duplicate`） |
| 4 | MEDIUM | 一覧のメールを作った利用者に保存する | **一部だけ対応**: 人間の利用者はメールが必須（`users_human_email` の CHECK、通知が前提にする）なので、作るときは一覧のメール（Keycloak の利用者のメールと同じ出どころ）を入れる。最初のサインインの確認で、トークンのメールが違い、ほかの誰も使っていなければトークンのメールに置き換える（`email_updated`）。CHECK を緩める変更はこの MR ではしない |
| 5 | MEDIUM | `upper(employee_number)` の比較に索引が無い | `users_employee_number_upper`（`upper(employee_number)`、一意ではない: 今の一意の索引は大文字小文字を区別し、違いだけの 2 件はサインインが `employee_number_ambiguous` で拒む） |
| 6 | MEDIUM | 実行全体の期限と、結び付いた身元の読み出しの上限が無い | 1 回の実行は `interval_secs` まで（FG-AUTH-0032 `reason=deadline`）。結び付いた身元は一覧の subject だけを 1 000 件ずつ読む |
| 7 | MEDIUM | 複数の worker が同時に同期する | セッションの勧告ロック（`pg_try_advisory_lock`、プールから外した接続。閉じれば必ず外れる）。取れなければ info `forge.auth.directory_sync_busy` で飛ばす |
| 8 | MEDIUM | 失敗した回でもそれまでの人は書かれている | runbook に明記（1 人 1 変更、次の回は同じ結果に収束する） |
