# ADR-0044: PC の接続 — ブラウザのループバック（主）とデバイスコード（予備）で PC に 2 つのトークン、PC に結びつけた更新と取り消し

**Date**: 2026-12-04
**Status**: proposed（accepted は計画 24 の P1〜P2 のレビューの後）
**Deciders**: 利用者（2026-12-04 の計画 24 §2）、Claude（保守者）

## Context

gstn と Claude Code を GitStation につなぐには、今は画面でトークンを作ってコピーし、ワークスペースごとの `.mcp.json` と環境変数に
貼る（計画 24 §1）。リポジトリが変わるたびに設定し直し、トークンが平文で残り、期限が切れると止まる。PC で 1 回の操作にしたいが、
トークンはこれまで **セッションからしか発行しない**（ADR-0019 Amendment M2 4、FG-AUTH-0002 `session_required`）。gstn はブラウザの
セッションを持たないので、PC がトークンを受け取る別の安全な経路と、期限の前に自分で更新する方法が要る。利用者の決定（2026-12-04）:
主の経路はブラウザのループバック（押すのは「接続する」1 回、コードの見比べもポーリングも無い）、RFC 8628 のデバイスコードは
ローカルのブラウザが無いときの予備。

## Decision

1. **ブラウザのループバック（主）**。利用者は GitStation の唯一のブラウザのログインである Keycloak の SSO で既にサインインしている
   （身元は SSO が決める）。
   - `gstn setup` は `127.0.0.1`（または `[::1]`）の空いたポートで待ち受け、PKCE（RFC 7636、**S256 だけ**）の `code_verifier`
     （43〜128 文字）と `state` を作り、ブラウザで `/-/connect?redirect_port=<port>&state=<state>&code_challenge=<S256>&client_name=<PC 名>`
     を開く。
   - 画面は PC 名を出し、本人が **「接続する」を 1 回押す**。そのとき 1 つの変更で `forge.device_authorizations`（`kind = loopback`）の行を
     pending → approved で書き、**一度だけの認可コード**（`fga_` + 256 bit。保存するのは SHA-256 だけ）を作る。コードは
     `code_challenge`・`redirect_host`・`redirect_port` に結びつき、期限は **5 分**（監査 `device_authorization.approved`）。
   - **戻し先は `http://127.0.0.1:<port>/callback` か `http://[::1]:<port>/callback` だけ**（`?code=…&state=…`）。ホストは固定で、
     ほかのホスト・`localhost`・パラメータから受け取ったホストには決して戻さない。ポートは明示で 1024〜65535（DB の CHECK
     `device_authorizations_redirect_host` / `_redirect_port` も確かめる）。`state` は `[A-Za-z0-9-._~]` の 1〜128 文字だけをそのまま返す
     （gstn が自分の値と比べる）。「キャンセル」は行を作らず `error=access_denied` で戻す（P3）。
   - gstn は `code`・`code_verifier`・待ち受けたホストとポートで交換し、2 つのトークンを **一度だけ** 受け取る。S256(verifier) が
     challenge と違えば `pkce_mismatch`、ホストかポートが違えば `redirect_mismatch`（監査しない失敗の回数 `failed_exchanges` だけを
     数え、**3 回目の失敗でコードを expired にする**: `too_many_attempts`）。使用済みは `consumed`、期限切れは `expired`（FG-AUTH-0033）。コードの照合・比較の手がかりを人が見比べる必要は無く、ポーリングも無い。
2. **デバイスコード（予備、ローカルのブラウザが無いとき: SSH 先など）**。RFC 8628 の形（`kind = device_code`）。
   - PC（gstn）が開始を頼むと、サーバーは **device_code**（`fgd_` + 256 bit の乱数の 16 進。保存するのは SHA-256 だけ、
     forge_ro には見せない）と **user_code**（20 文字の英字 `BCDFGHJKLMNPQRSTVWXZ` から 8 文字、約 34.6 bit。母音が無いので語にならず、
     `0/O`・`1/I` の取り違えも無い。表示は `XXXX-XXXX`、入力は大小・`-`・空白を無視）を返す。期限は **10 分**、ポーリングの間隔は
     **5 秒**。5 秒より早い問い合わせには `slow_down` を返す（RFC 8628 §3.5。PC は間隔を 5 秒延ばす）。
   - 開始は匿名（PC にはまだ資格情報が無い）。行には PC 名（`client_name`、1〜80 文字、制御文字・見えない書式文字は不可）と要求元の
     IP（`requested_ip`）を残し、監査の行 `device_authorization.started`（actor `anonymous`）を書く。待っている user_code は
     重ならない（部分一意索引。生成が重なれば作り直す）。
   - 承認の画面には PC 名・要求元 IP・コードを出し、承認する人の IP が要求元と違えば警告する（止めはしない: NAT・VPN・プロキシで
     同じ PC でも違うことがある）。承認・拒否はコードを入力した人の判断で、`approved_by`・`approved_ip` を残す
     （監査 `device_authorization.approved` / `.denied`）。
   - 承認された行を PC が device_code で問い合わせると、トークンを渡す。2 度目の問い合わせ・知らない device_code は
     FG-AUTH-0033（`reason=consumed|unknown`）。
3. **両方に共通**（`forge.device_authorizations`、種類 `kind` で分ける。種類ごとの列は CHECK `device_authorizations_kind_fields`）。
   - **承認はブラウザのセッションの本人だけ**（トークンからは不可。`authorize()` が決め、forge-db も `session_required` で断る）。
   - 状態は **pending → approved / denied / expired、approved → consumed / expired** だけ（DB のガード
     `device_authorizations_guard`。終わった状態は変わらず、種類・秘密のハッシュ・challenge・戻し先も変わらない）。期限を過ぎた行は
     次の問い合わせ・交換、または worker の掃除（`device_sweep`、60 秒ごと）で expired にする。
   - `slow_down` の判定と問い合わせ時刻の記録は 1 つの `UPDATE … RETURNING`（同時の問い合わせは 1 つだけが答えを受け取り、残りは
     `slow_down`）。
   - **トークンを渡すのは一度だけ**: 同じトランザクションで PC（`forge.devices`）と 2 つのトークンを作り、行を consumed にする。
     この書き込みの actor は **承認した本人**（承認がその人の判断なので。`source_ip` は PC）。監査は
     `device_authorization.consumed`・`device.created`・`token.created` × 2（イベント `token.created` × 2）。
4. **PC に結びつけたトークン**（`forge.devices`、`forge.tokens.device_id`）。1 つの承認で 2 つ:
   - gstn / git 用: `read_repository`・`write_repository`・`api`、`is_agent = false`、名前 `gstn: <PC 名>`。
   - Claude Code 用: 同じスコープ、`is_agent = true`（ADR-0017 §4.0 の制限がそのまま効く）、名前 `Claude Code: <PC 名>`。
   - `admin` などそれ以外のスコープは付けない。期限は **90 日**。
5. **更新 = 同じ PC・同じスコープ・同じ is_agent で置き換える**。PC のトークンは、残りが **14 日を切ったら** 自分の新しい
   トークンを 1 つ受け取れる（`tokens.replaces_token_id` = 古いトークン。名前・スコープ・is_agent・device_id は古いものと同じで、
   DB のトリガー `tokens_device_guard` も確かめる）。
   - 古いトークンは **新しいトークンが初めて使われたとき** に失効（`revoked_reason = 'rotated'`、監査 `token.revoked`）。
     使われなくても **24 時間** で失効（worker の `device_sweep`。1 行ずつの変更で、失敗した行は `error_code` 付きで記録して次へ進む）。
   - 更新は自分の操作 `DeviceTokenRotate` で決める（**トークンでだけ**、自分のトークンだけ、`api` スコープ。セッションからは不可）。
     置き換えるのは **その要求が認証に使ったトークン** で、所有者が呼び手と違えば FG-AUTH-0034 `owner_mismatch`。
     残りが 14 日以上は `too_early`、PC に結びつかないトークンは `not_device_bound`、取り消した PC は `device_revoked`、
     失効・期限切れのトークンは認証の段階で FG-AUTH-0001。
   - **再利用の検出**: 1 つのトークンの置き換えは 1 回だけ（部分一意索引）。新しいトークンがまだ使われていない間に古いトークンで
     もう一度更新しようとしたときは、応答を失った PC とみなして FG-AUTH-0034 `already_replaced` で断るだけ（何も取り消さない）。
     新しいトークンが使われた後に古いトークンで更新しようとした（`replaced_token_rotated`）、または新しいトークンの初めての使用で
     古いトークンが失効してから **60 秒** を過ぎて古いトークンが使われた（`rotated_token_used`）ときは、トークンが 2 か所にあるとみなし、
     **その PC をまるごと取り消す**（actor `system`、要求元の IP を残す。監査 `device.revoked` に `reason = token_reuse`）。
     60 秒の内は、同じ PC で処理中だった要求とみなし、ふつうの失効（FG-AUTH-0001）で断るだけ。
     答えは FG-AUTH-0035 `DeviceTokenReuseDetected`（alert、runbook `device-token-reuse`）。24 時間の掃除で失効した古いトークン
     （新しいトークンが一度も使われていない）は再利用とみなさず、ふつうの失効（FG-AUTH-0001）。
   - 置き換えはトークンからのトークンの発行ではない（ADR-0019 Amendment 2026-12-04）。
6. **PC の取り消し = その PC のトークンをすべて失効**（`devices.revoked_at`、トークンは `revoked_reason = 'device_revoked'`）。
   1 つの変更で、監査は `device.revoked` と失効したトークンごとの `token.revoked`（イベントも）。取り消した PC には置き換えも
   新しいトークンも作れない（DB のガード）。ユーザー設定に「接続している PC」の一覧と「この PC の接続を外す」（P3）。
7. **有効なトークンの上限（FG-AUTH-0008 `active_limit`、50）に PC のトークンも数える**。
   - PC を接続する（consumed にする）には **2 つ分の空き** が要る。足りなければ FG-AUTH-0008 `reason=active_limit`、何も書かず
     行は approved のまま（利用者が古いトークンを失効させれば、期限の 10 分の内に PC がもう一度問い合わせて受け取れる）。
   - **置き換えは上限で断らない**: 1 対 1 で、古いものは初めての使用か 24 時間で失効するので、増えるのは PC ごとに一時的に 1 つまで。
     上限ちょうどの人の PC が更新できずに止まることはない。
   - 画面から作る個人のトークンは、PC のトークンを含めて 50 を数える（今までどおり）。
8. **監査とエラー**（Keycloak の SSO が身元、承認はそのセッション）: 監査の resource は承認の行が `device_authorization`（id）、PC とトークンは所有者（`user`, user_id。ADR-0019 §5）。
   新しいエラーは FG-AUTH-0033 `DeviceCodeInvalid`（知らない・期限切れ・使用済みのコード、承認できない状態）と FG-AUTH-0034
   `DeviceTokenRotationRefused`。ポーリングの `authorization_pending`・`slow_down`・`access_denied`・`expired_token` は
   エラーではなく問い合わせの答えで、**`200` の `status`** で返す（RFC 8628 の 400 の形にはしない: エラーの形
   `error_code`・`request_id` は失敗だけに使い、クライアントは gstn だけなので RFC の形に合わせる利点が無い。P2 で決定）。
   FG-AUTH-0035 `DeviceTokenReuseDetected` は上の再利用の検出、FG-AUTH-0036 `DeviceApprovalNeedsConfirmation` は §9 の 2 度目の確認。
   - 操作（P2）: `DeviceConnectStart`・`DeviceConnectToken`（公開）、`DeviceConnectApprove`（セッションだけ、人だけ）、
     `DeviceList`（`read_api`）・`DeviceRevoke`（`api`、自分の PC だけ）、`DeviceTokenRotate`（トークンだけ）。どれも権限の表に許可と拒否の行がある。
   - ルート（P2）: `POST /api/v1/device-connections`（開始）、`POST /api/v1/device-connections/token`（`grant_type` =
     `device_code` | `loopback`）、`GET /api/v1/user/device-connections/pending?user_code=`、`POST …/decide`、`POST …/loopback`、
     `GET /api/v1/user/devices`、`DELETE /api/v1/user/devices/{id}`、`POST /api/v1/user/device-token/rotate`。
   - 数え方: 結果ごとに構造化ログの出来事 `forge.device.connect_started` / `.connected`（`flow`）/ `.decided` /
     `.loopback_approved` / `.revoked` / `.rotated`（`request_id` 付き）。`/metrics` の口は未実装（`Metrics` は PLANNED）なので、
     数はログから数える。
9. **P2（ルート）で必ず満たすこと**（P1 のレビューで決めた要件。P2 で実装済み）:
   - 匿名の開始（デバイスコードの開始、ループバックの交換）には **送信元アドレスごとの回数の制限** を付ける（429、登録済みのコード）。
   - 承認の画面（`/-/connect` とデバイスコードの入力）は **POST だけ**で決め、**CSRF の対策**（セッションに結びつくトークンと
     Origin の確認）を付ける。GET は同意の画面を出すだけで何も書かない。
   - 同意の画面には **PC 名と戻し先のポート**（ループバック）、PC 名・要求元 IP・コード（デバイスコード）を出す。
   - デバイスコードで要求元のアドレスと承認する人のアドレスが違うときは、警告だけでなく **明示の 2 度目の確認**（「別の場所の PC を
     承認します」のチェック）を求めてから承認する。
   - 実装（P2）: 開始はアドレスごとに 1 分 20 回、トークンの要求（ポーリングと交換）は別に 1 分 120 回（5 秒ごとのポーリングは
     1 分 12 回なので、1 つのアドレスの後ろの PC 10 台分。1 つのコードの速さは `slow_down` が抑える）。超えると FG-WEB-0010、
     `Retry-After`。本文を読む前に数える。
   - アドレス（P2 のレビュー）: アドレスはソケットの相手。相手が `server.trusted_proxies`（既定は無し、ADR-0016 §9 の鍵）に
     入っているときだけ `X-Forwarded-For` を読み、右から最初の信頼しないアドレスを使う。信頼するプロキシが使えるアドレスを
     渡さなければ **不明** とし、回数はプロキシのアドレスで数え、承認は必ず 2 度目の確認を求める（FG-AUTH-0036
     `reason=address_unknown`）。nginx（`ops/linux/nginx/gitstation.conf`）は `X-Forwarded-For` を `$remote_addr` で置き換え、
     2 つのルートに `limit_req` を付ける。`user_code` の照会の失敗は人ごとに 10 分で 10 回まで（超えると正しいコードも
     FG-WEB-0010、総当たりの手がかりにしない）。
     承認は POST だけで、セッションの CSRF の確認（`X-GitStation-CSRF` と Origin、`crate::csrf`）を通る。ループバックの同意の POST は
     画面に出した PC 名とポートを送り返し、コードはそれに結びつく。2 度目の確認は `confirm_other_address: true`
     （無ければ FG-AUTH-0036、何も書かない）。同意とコード入力の画面そのもの（SPA）は P3 で実装: `/-/connect`（PC 名と戻り先のポート、「接続する」は ADR-0025 §5.4 と同じ押せるまでの待ち、戻るのは表示したループバックのポートだけ、「キャンセル」は何も書かずに `error=access_denied` で戻す）、`/-/connect/device`（要求元のアドレス、違うか不明なら確認の印が無いと承認できない）、アカウントの設定の「接続している PC」（`?tab=devices`、「この PC の接続を外す」）。

## Alternatives Considered

### 今のまま画面でトークンを作って貼る
- **Pros**: 新しい仕組みが要らない。
- **Cons**: 平文のコピーが残る。期限で止まる。リポジトリごとの設定が要る（計画 24 の問題そのもの）。
- **Why not**: 利用者の依頼に答えない。

### デバイスコードだけ（最初の案）
- **Pros**: どの端末でも同じ手順。PC に空いたポートが要らない。
- **Cons**: 人が 8 文字のコードを打ち（または見比べ）、PC はポーリングする。コードの横取り（フィッシング）を人の注意に頼る。
- **Why not**: 利用者の決定（2026-12-04）。ブラウザのある PC では「接続する」1 回で済むループバックを主にし、デバイスコードは SSH 先などの
  予備に残す。ループバックは IdP の設定を変えない（身元は GitStation のセッション = Keycloak の SSO、戻し先は GitStation 自身が作る）。

### ループバックで `localhost` や任意の戻し先を許す
- **Pros**: 他のクライアントにも使える。
- **Cons**: `localhost` は名前の解決で別のアドレスになりうる。任意のホストはコードを外へ流す（open redirect）。
- **Why not**: 戻し先は `127.0.0.1` / `[::1]` と明示のポートだけ。コードは PKCE と戻し先のポートに結びつき、横取りしても verifier が無ければ使えない。

### 更新をトークンからのトークン発行として許す
- **Pros**: 実装が単純。
- **Cons**: 漏れたトークンがスコープを広げたり、失効を越えて生き延びたりできる（ADR-0019 Amendment M2 4 が禁じた理由）。
- **Why not**: 置き換えは同じ PC・同じスコープ・同じ is_agent に限り、古いものは必ず失効し、PC の取り消しで全部が止まる。
  これは発行ではなく、既にある許可の期限の延長である。

### PC のトークンを上限の外にする
- **Pros**: 上限の人でも PC をつなげる。
- **Cons**: 1 人が持つ有効な資格情報の数が上限で抑えられなくなる。
- **Why not**: 上限の目的（漏えいの面を抑える）に反する。置き換えだけを例外にすれば足りる。

## Consequences

### Positive
- PC で 1 回承認すれば gstn・git・Claude Code が動き、90 日ごとの更新は自動。トークンの平文のコピーが無くなる。
- PC 単位で一覧・取り消しができ、紛失した PC を 1 回で止められる。

### Negative
- テーブル 2 つと tokens の列 2 つ、ガードのトリガー 3 つ、worker の仕事 1 つ（`device_sweep`）、操作 1 つ（`DeviceTokenRotate`）が増える。
- device_authorizations の古い行の削除（保持の期間）は後で決める（P6 の doctor と合わせる）。

### Risks
- **ループバックの横取り**: 同じ PC のほかのプロセスが戻し先のポートを先に取る、またはコードを覗く。→ コードは S256 の verifier が
  無ければ交換できず、5 分・一度だけ。gstn は `state` を照らし合わせる。悪意あるページが `/-/connect` を開かせても、押すのは本人で、
  コードは本人の PC の 127.0.0.1 にしか戻らない（ホストは固定）。
- **デバイスコードの横取り（フィッシング）**: 攻撃者が自分の PC で開始したコードを本人に承認させる。→ 承認の画面に PC 名・要求元 IP・
  コードを出し、IP が違えば警告する。承認はセッションの本人だけ。
- **device_code の総当たり**: 256 bit でハッシュだけを保存。user_code（約 34.6 bit）は承認にセッションが要り、10 分で切れる。
  開始の回数の制限は P2（§9）。ループバックのコードは 3 回の失敗で使えなくなる。
- **置き換えの応答の紛失**: 新しいトークンを受け取れなかった PC が古いトークンでもう一度更新しても、新しいトークンが使われていなければ
  `already_replaced` で断るだけで PC は取り消さない。→ gstn は更新を再試行してよいが、`already_replaced` を受けたら再試行をやめ、古い
  トークンが使える 24 時間の内に `gstn setup` のやり直しを案内する（P4）。新しいトークンを受け取った後の古いトークンの使用は 60 秒までに
  とどめる（処理中の要求だけ）。
