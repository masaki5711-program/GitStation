# forge × kanflow 連携と外部 API の設計（v0.1 ドラフト）

- 作成日: 2026-10-26
- **2026-11-01 利用者の決定で追加**: F-36（kanflow から MR を承認する）。ADR-0023 の Amendment。
- 関連: 全体計画 `01-product-plan.md`（特に §5 拡張性、§6 ローカル LLM）
- 状態: **確定（2026-10-26。§10 を推奨案で決定）。** ADR-0005 に記録した。kanflow の内部に
  依存する部分（§8）は、M3 の開始時に最新の kanflow のソースで確認する。
- **kanflow の現状についての注意**: 本書の kanflow に関する記述は、ローカルの
  `D:\app\kanflow`（2026-07-16 のコミット `6b5822e`）を調べた結果に基づく。
  別の PC で動いている最新の kanflow には、ここに書いていない機能がすでに実装されて
  いる可能性がある。そのため、連携は **forge が契約（API）を定め、kanflow はその契約を
  実装するアダプタを持つ** 形にして、kanflow の内部構造に依存しないようにした。
  kanflow 側の前提は §8 に「要確認」として列挙する。

---

## 1. 目的

要件（kanflow の PBI・受入基準・スプリント）と、実装（forge のブランチ・MR・
パイプライン・デプロイ）を **双方向に** 結びつける。単なるリンクの表示にとどめず、
**要件の情報をマージの判断に使い、開発の事実を計画と振り返りに戻す。**

### GitLab ではなぜ実現できなかったか

| GitLab での限界 | forge で可能にすること |
|---|---|
| 外部の課題管理ツールとの連携は、ほぼリンクの表示と、`Closes #123` による自動クローズに限られる | イベントに基づいて状態を双方向に同期する。kanflow 側のルール（PO による完了確認など）も守る |
| マージの条件に外部ツールの状態を入れるには、CI のジョブで外部 API を呼ぶなどの工夫が要る | **Checks API** に kanflow を直接の提供者として登録できる（§5.4） |
| AI 機能（GitLab Duo）はクラウド前提で、社外にコードを出せない環境では使えない | ローカル LLM で、**PBI の受入基準と差分を突き合わせる** |
| 自前のプロジェクト管理ツールの文脈（スプリント、ベロシティ、デイリースクラム）を、コードレビューやデプロイに反映できない | 両方のデータを持つ前提で機能を設計できる |

---

## 2. 用語と識別子

| 用語 | kanflow 側 | forge 側での参照形式（提案） |
|---|---|---|
| プロジェクトの結びつけ（バインディング） | Project | kanflow のプロジェクト 1 つに、forge の **仕様（`spec`）とシステム開発（`system`）のリポジトリを複数** 結びつけられる。**kanflow の画面から API で登録・解除できる**（`03` §7.1） |
| PBI | ProductBacklogItem（プロジェクト内の連番 `displayId`） | **`PBI-<displayId>`**（例: `PBI-123`）。**既存の kanflow の形式をそのまま使う**（ユーザー確認済み） |
| タスク | SprintBacklogItem | `PBI-<displayId>.<n>`（例: `PBI-123.2`。PBI 内での連番。**提案**。K-3 を確認してから決める） |
| Icebox | IceboxItem | `ICE-<n>`（例: `ICE-45`。**提案**） |
| リリース | ReleaseBacklogItem（`releaseVersion`） | 版の文字列（例: `v1.4.0`）で突き合わせる |
| ユーザー | User（`email`、`employeeNumber`） | email で突き合わせる。社員番号は補助に使う |

- 参照はコミットメッセージ、ブランチ名、MR のタイトルと説明から検出する。検出の正規表現は
  バインディングごとに設定できる。
- **実際の書き方は 1 通りではない**（現在の「開発」タブの表示から確認、§8.3）。
  ブランチ名は `fix/L2-pbi-43-e1-until-precision` のように **小文字で、途中に接頭辞が付く**。
  MR のタイトルは `(PBI #43)` の形。既定の検出規則は **大文字小文字を区別せず、
  `PBI-43` / `pbi-43` / `PBI #43` / `PBI#43` / `PBI_43` のいずれも拾う**（`/(?<![a-z0-9])pbi[-_ ]?#?(\d{1,7})(?![0-9])/gi`。
  2026-10-30 訂正: 以前の `(?i)\bpbi[-_ #]?(\d+)\b` は区切りが 1 文字だけなので `PBI #43` を拾えず、`\b` は `x_pbi-4` も拒む。
  kanflow の第 0 段 K1 と同じ規則にし、バインディングの既定値は kanflow の規則と一致させる）。
  `pbi-430` を `pbi-43` と誤認しないよう、数字の後ろは境界で区切る。検出規則には、実際に
  使われている書き方の一覧をテストケースとして持たせる。
- 例: ブランチ `feature/PBI-123-login-form`（**既存の kanflow の規則**）、コミット `fix(auth): lock after 5 failures (PBI-123)`。
- **`PBI-123` はプロジェクト内の連番なので、それだけではどのプロジェクトか決まらない。** どのプロジェクトかはバインディングで決める。forge のリポジトリが結びついている kanflow のプロジェクトの中で `PBI-123` を探す。1 つのリポジトリを複数の kanflow のプロジェクトに結びつけることは禁止する（参照があいまいになるため）。
  **2026-12-07 改訂**: 禁じるのは「PBI を解決する結びつけ」を 2 つの kanflow のプロジェクトに持つことだけ。`resolves_work_items = false` の結びつけ（共有の仕様）は、解決する結びつけと並べてよい（ADR-0016 Amendment 2026-12-07）。
- forge の内部と API では、作業項目を **`(kanflow のプロジェクト ID, PBI-123)` の組** で識別する。
- 自動で検出するほか、MR の画面から手動でリンクを付け外しできる。

---

## 3. 連携機能の洗い出し

**優先度**: Must / Should / Could（`01` §3 と同じ定義）。**段階**: 連携の第 1 段（M3）、
第 2 段（M4）、第 3 段（M5、LLM）、~~第 4 段（M7、文書ポータル）~~（2026-11-01: 文書ポータルは取り下げ。第 4 段の F-15 などは、リポジトリの画面の機能として再検討）。

### 3.1 つなぐ（トレーサビリティ）

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-1 | **相互リンク** | コミット・ブランチ・MR から PBI / タスクへのリンクを自動で検出する。kanflow の PBI の**既存の「開発」タブ**（§8 K-9）を forge でも動かし、さらにパイプライン、チェック、デプロイの状況を追加する。参照の形式は既存のブランチ名の規則に合わせる | Must | 1 |
| F-2 | **タスクからブランチと MR を作る** | kanflow のタスクのボタンから、命名規則に沿ったブランチと、ドラフトの MR を作る。MR の説明には PBI のユーザーストーリーと受入基準が入る | Must | 1 |
| F-3 | **MR の画面に要件を表示** | MR の画面に PBI のユーザーストーリー、受入基準、スプリント、PO を表示する。レビュアーが「何のための変更か」をその場で確認できる | Must | 1 |

### 3.2 判断に使う（マージとパイプライン）

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-4 | **受入基準の AI 照合** | ローカル LLM が受入基準を 1 項目ずつ差分とテストに突き合わせ、「満たしている / 一部 / 根拠なし」をチェックリストとして MR に表示する（`01` L-3） | Must | 3 |
| F-5 | **作業項目チェック** | kanflow を Checks API の提供者にする。例: 「Ready の PBI にリンクしている」「今のスプリントに入っている」。保護ブランチで必須にできる | Must | 1 |
| F-6 | **Definition of Done の確認** | PBI ごとに、すべての MR がマージ済み・パイプラインが緑・デプロイ済みかを集計し、kanflow で「完了の候補」として表示する。**完了の確定は PO が行う**（自動では完了にしない） | Should | 2 |
| F-7 | **レビュアーの推薦** | CODEOWNERS と、kanflow の担当者別の負荷（タスク数、見積）を合わせて、レビュアーを推薦する | Could | 3 |

### 3.3 状態を同期する

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-8 | **タスクの状態の自動更新** | ブランチを push した、または MR を作った → タスクを `in_progress` に。MR をマージした → タスクを `done` の候補に（自動で `done` にするかはバインディングの設定で選ぶ）。完了コメントに MR へのリンクを入れる | Must | 1 |
| F-9 | **停滞の検出** | 「進行中のタスクに N 日コミットがない」「タスクは完了なのに MR が開いたまま」など、ずれを検出して両方の画面に表示する | Should | 2 |

### 3.4 リリースとデプロイ

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-10 | **リリースとタグ・デプロイの対応** | kanflow のリリース（`releaseVersion`）と、forge のタグや本番デプロイを対応づける。本番デプロイに成功したら、kanflow のリリースの状態と日付を更新する | Must | 2 |
| F-11 | **リリースノートの自動生成** | マージ済みの MR を PBI ごとにまとめ、LLM が利用者向けの文章（ja / en / id）にする。kanflow の `releaseNote` に下書きとして入れ、PO が確定する | Should | 3 |
| F-12 | **パイプラインの失敗を課題として登録** | main のパイプラインや本番デプロイが失敗したら、LLM による原因診断（`01` L-7）を付けて kanflow の Icebox に登録する（重複はまとめる） | Should | 3 |

### 3.5 スクラムの運用を助ける

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-13 | **デイリースクラムの下書き** | メンバーごとに、前日のコミット、MR、レビュー、パイプラインの結果を集め、LLM が「昨日やったこと」を下書きする。本人が確認してから記録する | Should | 3 |
| F-14 | **スプリントの開発指標** | MR のリードタイム、レビュー待ちの時間、パイプラインの失敗率、手戻り（再オープン、revert）をスプリントごとに集計し、kanflow の振り返り（KPT、レトロ統合）とバーンダウンに提供する。**数値はコードで集計し、LLM は解説だけを行う** | Should | 2 |
| F-15 | **仕様書の変更通知** | PBI の `referenceDoc` が forge の~~文書ポータルの文書~~ リポジトリ内の仕様（要件 ID または `spec/` のパス）を指すとき、その仕様が改訂されたら PBI に「Ready の後に仕様が変わった」と表示する（2026-11-01: 文書ポータルを取り下げ、参照先をリポジトリの仕様に読み替え） | Should | 4 |
| F-16 | **レビューから Icebox へ** | MR のコメントにある「後で対応」を、ボタン 1 つで kanflow の Icebox に送る（kanflow のタスクにある「Icebox へ送る」と同じ導線） | Could | 1 |
| F-17 | **見積の振り返り** | タスクの見積と実績、MR の規模とリードタイムを比べ、見積の傾向を示す | Could | 3 |

### 3.6 AI 同士をつなぐ

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-18 | **kanflow のチャットに forge の道具を提供** | kanflow のチャット（ツール呼び出し方式）から、「この PBI の開発状況は？」「今のスプリントで失敗しているパイプラインは？」に答えられるよう、forge が**読み取り専用の道具**を提供する（§6）。kanflow の道具と同じ形（JSON Schema）で定義する | Should | 3 |
| F-19 | **forge の LLM が kanflow の文脈を使う** | AI レビューと失敗診断のときに、forge が kanflow から PBI と受入基準を取得する（§4 の作業項目プロバイダ） | Must | 3 |
| F-20 | **多言語** | MR の要約、リリースノート、デイリースクラムの下書きを ja / en / id で出す。インドネシアのメンバーとのやり取りを助ける | Should | 3 |

### 3.7 追加の便利機能（現在の運用の実例から検討）

現在の「開発」タブの実例（§8.3）から読み取れる運用の特徴をもとに検討した。
1 つの PBI が複数のリポジトリにまたがる、ブランチ名に層の接頭辞（`L2`、`Linfra`）が付く、
日本語とインドネシア語が混在する、MR がクローズされることがある。

**クローズと漏れへの対応**

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-21 | **クローズ理由の記録** | MR をマージせずに閉じるとき、理由を選ぶ（別の MR に置き換えた／方針の変更で不要／分割した／その他）。「置き換えた」なら新しい MR とつなぎ、PBI の履歴が途切れないようにする。「残作業あり」なら、ボタン 1 つで kanflow の Icebox に送る | Must | 1 |
| F-22 | **PBI 番号のない MR の検出** | 参照のない MR に警告を出し、今のスプリントの PBI からタイトルと変更内容に近い候補を示す（第 1 段は文字列の一致、第 3 段で LLM）。ボタン 1 つでリンクする | Must | 1 |
| F-23 | **ブランチ名の規則の確認と提案** | バインディングごとにブランチ名の規則（例: `<type>/<層>-pbi-<番号>-<要約>`）を設定し、push のときに外れていれば警告する（拒否はしない）。F-2 のブランチ作成もこの規則に従う | Should | 1 |

**複数のリポジトリにまたがる PBI**

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-24 | **PBI 単位の MR のまとめ（MR セット）** | 1 つの PBI に属する、複数のリポジトリの MR を 1 つのセットとして表示する。「全部が承認済み・チェック成功」になったかを一目で確認でき、**マージの順序**（例: 基盤 → アプリ）を指定できる | Should | 2 |
| F-25 | **PBI の開発サマリー** | PBI に関わるすべての MR を、リポジトリと層ごとにまとめ、LLM が利用者の言語（ja / id）で要約する。「PBI-43 では 2 リポジトリで 6 件の MR。基盤の配線と負荷試験、ETL のアクセス制御…」のように。スプリントレビューや PO の確認に使う | Should | 3 |
| F-26 | **影響範囲の地図** | PBI ごとに、変更したリポジトリ、層、主なディレクトリを集計して表示する（数値はコードで集計） | Could | 2 |

**コードから要件へ（トレーサビリティの逆向き）**

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-27 | **blame から PBI へ** | forge のファイル表示と blame で、各行を最後に変えた MR と **PBI** を表示する。「この行はなぜこうなっている？」に、PBI のユーザーストーリーと受入基準で答えられる。保守と障害調査で特に役立つ | Should | 2 |
| F-28 | **PBI で変更したファイルの一覧** | kanflow の PBI 画面に、その PBI の MR で変更したファイルの一覧を出す。後から似た変更をするときの手がかりになる | Could | 2 |

**スクラムの運用**

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-29 | **レビュー依頼を kanflow の「自分のタスク」に表示** | forge でレビューを頼まれた MR を、kanflow のトップページの自分のタスクに並べる。2 つのツールを行き来しなくて済む | Should | 1 |
| F-30 | **レビューの負荷をキャパシティに反映** | レビューにかかった時間（forge で計測）を、kanflow のキャパシティゲージと担当者別の負荷に反映する。レビューも作業として見えるようにする | Could | 2 |
| F-31 | **スプリントレビュー資料の下書き** | スプリントでマージ・デプロイした変更を PBI ごとにまとめ、デモの URL（デプロイ先の環境）を付けて、スプリントレビューの下書きにする | Should | 3 |
| F-32 | **デプロイと凍結期間をカレンダーに表示** | forge のデプロイ予定、実績、リリースの凍結期間を kanflow のカレンダーに表示する。凍結期間中の本番デプロイは forge が警告する | Could | 2 |
| F-33 | **見積の参考情報** | PBI を Ready にするとき、過去の似た PBI（同じエピック、同じ層）の MR の件数、規模、リードタイムを参考として示す（数値はコード、類似の判断は LLM） | Could | 3 |

**運用と障害**

| # | 機能 | 内容 | 優先度 | 段階 |
|---|---|---|---|---|
| F-34 | **障害と PBI の結びつけ** | 本番デプロイの失敗やロールバックが起きたら、その原因になったデプロイに含まれる PBI を特定して、両方に記録する。修正の MR も同じ PBI（または新しい Icebox の項目）にリンクする | Should | 2 |
| F-35 | **マージ済みの TODO を Icebox へ** | マージされた差分に新しく加わった `TODO` / `FIXME` を、PBI へのリンク付きで Icebox の候補として示す（自動では登録しない） | Could | 3 |
| F-36 | **kanflow から MR を承認する（2026-11-01 利用者の決定）** | kanflow の PBI 画面・「自分のタスク」から、その PBI の MR を **承認 / 承認の取り消し** できる。仕様の変更の承認者（エンジニアでない人を含む）が kanflow から承認できるようにする。forge では §5.3 の代理実行で **押した本人** として `authorize()`（新しい Action `MergeRequestApprove`）が判定し、監査ログに「kanflow（○○さんの代理）」と残す。承認の規則（必要な人数・承認者の条件・保護ブランチ）は forge が持ち、kanflow は表示と操作だけ。マージそのものは forge で行う | Must | 1 |

---

## 4. 作業項目プロバイダ（forge → kanflow の契約）

forge は kanflow を直接知らない。`WorkItemProvider` という **汎用の契約** を定め、
kanflow はその契約を実装する（forge 内の Issue や、将来の他のツールも同じ契約で差し込める）。

### 4.1 forge 側の trait（概略）

```rust
pub trait WorkItemProvider: Send + Sync {
    /// 参照の文字列（PBI-123 など）を作業項目に解決する。
    async fn resolve(&self, ctx: &CallCtx, r: &WorkItemRef) -> Result<WorkItem, ForgeError>;
    /// 開発の事実（MR のマージなど）を通知する。状態をどう変えるかは提供者が決める。
    async fn notify(&self, ctx: &CallCtx, ev: &DevEvent) -> Result<NotifyOutcome, ForgeError>;
    /// 参照の検出に使う正規表現（バインディングごと）。
    fn ref_pattern(&self, binding: &Binding) -> &Regex;
}
```

### 4.2 kanflow が実装する HTTP API（提案）

ベースパス: `https://<kanflow>/api/integration/v1`。認証は forge 用の連携トークン
（`Authorization: Bearer`）。**すべてのリクエストに `X-Request-Id`** を付け、kanflow 側の
ログでも追跡できるようにする。

| メソッド | パス | 内容 |
|---|---|---|
| `GET` | `/projects/{project_id}` | プロジェクト（ID、名前、メンバーとロール、今のスプリント） |
| `GET` | `/projects/{project_id}/work-items/{ref}` | 作業項目 1 件（PBI / タスク / Icebox） |
| `GET` | `/projects/{project_id}/work-items?refs=PBI-1,PBI-2` | まとめて取得（MR に複数の参照があるとき） |
| `POST` | `/projects/{project_id}/work-items/{ref}/dev-events` | 開発イベントの通知（§5.5 の形式）。冪等キーでの重複排除が必須 |
| `POST` | `/projects/{project_id}/icebox` | Icebox への登録（F-12、F-16） |
| `GET` | `/sprints/{id}/members/workload` | 担当者別の負荷（F-7） |

**`GET /projects/{project_id}/work-items/PBI-123` の応答例**

```json
{
  "ref": "PBI-123",
  "type": "pbi",
  "title": "ログイン失敗が続いたらアカウントをロックする",
  "status": "ready",
  "user_story": "管理者として、不正ログインを防ぐために、連続失敗時にロックしたい",
  "acceptance_criteria": [
    { "id": "ac-1", "text": "5 回連続で失敗したら 30 分ロックする" },
    { "id": "ac-2", "text": "ロック中はエラーメッセージで解除時刻を示す" }
  ],
  "sprint": { "id": "spr_...", "name": "Sprint 24", "status": "active" },
  "po": { "email": "po@example.internal" },
  "assignees": [{ "email": "dev@example.internal" }],
  "tasks": [{ "ref": "PBI-123.1", "title": "ロック判定", "status": "in_progress" }],
  "url": "https://<kanflow>/projects/.../backlog/...",
  "updated_at": "2026-10-26T09:00:00+09:00"
}
```

- 受入基準は **項目ごとの配列** で返す（F-4 で項目単位に判定するため）。kanflow が受入基準を
  1 つのテキストで持っている場合は、アダプタ側で行ごとに分割する。
- 失敗時は `{ "error": { "code": "...", "message": "..." }, "request_id": "..." }`。
  forge はこれを `FG-INT-xxxx`（連携のエラー）に対応づけて記録する。

---

## 5. forge の外部 API（kanflow ほかの外部システム向け）

### 5.1 共通の約束

| 項目 | 方針 |
|---|---|
| 形式 | REST + JSON。ベースパス `/api/v1`。**OpenAPI 3.1 を Rust のコードから生成**する（`utoipa`。導入時に `search-first` で比較する） |
| バージョン | URL に含める。v1 の中では後方互換を保つ（フィールドの追加のみ可）。破壊的な変更は v2 |
| 認証 | 個人アクセストークン、サービスアカウントのトークン（どちらもスコープ付き・有効期限必須・ハッシュで保存）。OAuth2 は M8 |
| 識別子 | 外部に出す ID は不透明な文字列。MR はプロジェクト内の連番 `iid` も持つ |
| 一覧 | カーソル方式のページング（`?cursor=…&limit=…`）。`Link` ヘッダで次のページを示す |
| 書き込み | `Idempotency-Key` ヘッダで再送しても二重に実行しない |
| 楽観ロック | 応答の `ETag` を `If-Match` で送ると、競合したときに `412` を返す |
| エラー | `{ "error_code": "FG-…", "user_message": "…", "request_id": "…" }`。内部の情報は出さない（CLAUDE.md §3-3） |
| 流量制限 | トークンごと。`429` と `Retry-After` を返す |
| 追跡 | 受け取った `X-Request-Id` を引き継ぐ。なければ forge が発行し、応答ヘッダで返す |

### 5.2 主なリソース（連携に関わる部分）

| メソッド | パス | 内容 |
|---|---|---|
| `GET` | `/projects/{id}` ・ `/projects/{id}/branches` | プロジェクトとブランチ |
| `POST` | `/projects/{id}/branches` | ブランチの作成。`work_item` を付けると命名規則に従って名前を作る（F-2） |
| `POST` | `/projects/{id}/merge_requests` | MR の作成。`work_items` と `draft` を指定できる（F-2） |
| `GET` | `/projects/{id}/merge_requests/{iid}` | MR（状態、承認、チェック、リンクした作業項目） |
| `GET` `PUT` `DELETE` | `/projects/{id}/merge_requests/{iid}/work_items` | 作業項目のリンクの参照・追加・削除 |
| `GET` | `/work_items/{provider}/{ref}/dev_status` | **作業項目の開発状況をまとめて返す**（F-1。kanflow の PBI 画面が使う） |
| `GET` | `/projects/{id}/pipelines` ・ `/pipelines/{id}` ・ `/jobs/{id}/log` | パイプライン、ジョブ、ログ |
| `GET` | `/projects/{id}/deployments` ・ `/environments` | デプロイと環境（F-10） |
| `GET` | `/metrics/flow?binding=…&from=…&to=…` | 開発指標（F-14。リードタイム、レビュー待ち、失敗率、手戻り） |
| `GET` | `/users/{id}/activity?date=…` | 1 日の活動（F-13 の材料） |
| `POST` | `/integrations` ・ `GET` `/integrations/{id}` | 連携の登録（管理者のみ）。種類、接続先、バインディング、トークン |

**`GET /work_items/kanflow/{kanflow_project_id}/PBI-123/dev_status` の応答例**

```json
{
  "ref": "PBI-123",
  "branches": [{ "project": "app/portal", "name": "feature/PBI-123-login-form", "ahead": 4 }],
  "merge_requests": [{
    "project": "app/portal", "iid": 87, "title": "Lock account after repeated failures",
    "state": "open", "draft": false, "approvals": { "given": 1, "required": 2 },
    "checks": [
      { "name": "ci/pipeline", "conclusion": "success" },
      { "name": "forge/ai-review", "conclusion": "neutral", "summary": "指摘 2 件（HIGH 0）" },
      { "name": "forge/acceptance", "conclusion": "neutral", "summary": "2 項目中 1 項目に根拠あり" }
    ],
    "url": "https://<forge>/app/portal/-/merge_requests/87"
  }],
  "deployments": [{ "environment": "stg", "status": "success", "at": "2026-10-25T17:10:00+09:00" }],
  "done_candidate": false
}
```

### 5.3 代理実行（kanflow の利用者として操作する）

kanflow の画面で「ブランチを作る」を押したとき、forge では **押した本人** として
権限を判定し、監査ログにも本人を残す必要がある。

- kanflow はサービスアカウントのトークンに、ヘッダ `Forge-Act-As` を付けて呼ぶ。~~`Forge-Act-As: user:<email>`~~ → **相手は GitStation の利用者 ID（`usr_…`）か社員番号で指し、メールでは指さない**（2026-11-02 計画 11 で改訂。ADR-0021 はメールだけで利用者を結ばない。kanflow の `User.employeeNumber`、§8.4 K-7。ヘッダーの正確な形は ADR-0025（MR S1）で決める）。
- このヘッダを使えるのは、`act_as` スコープを持つサービスアカウントだけ。
- 認可は **サービスアカウントの範囲（結びつけたプロジェクト、許可した操作）と、本人の権限の
  共通部分** で判定する。判定は `forge-auth` の単一判定点で行い、権限マトリクスに行を加える。
- 監査ログには「kanflow（○○さんの代理）」と記録する。
- **状態を変える代理の操作には、本人が forge で 1 回確認した主張を要する**（2026-11-02 計画 11 で改訂。計画 11 §3.5 の案 B）: 承認・承認の取り消し・結びつけの変更は、forge の確認の画面（SSO のセッション）で本人が押した、5 分・1 回限り・メソッド + パス + SHA に結んだ主張を付けて送る（ADR-0017 決定 10 A、監査の `via_assertion_id`）。読み取りは主張なしでよい。代理で使える Action は許可リスト。正式には ADR-0025（MR S1、`security-reviewer` 必須）で決める。
- **セキュリティ上重要な設計のため、ADR と `security-reviewer` のレビューを必須にする。**
  将来は OAuth2 の認可コード方式（本人が同意する）に置き換えられるようにする。

### 5.4 Checks API（kanflow は作業項目チェックを登録する）

| メソッド | パス | 内容 |
|---|---|---|
| `POST` | `/projects/{id}/commits/{sha}/checks` | チェックの作成 |
| `PATCH` | `/projects/{id}/checks/{check_id}` | 状態の更新 |
| `GET` | `/projects/{id}/commits/{sha}/checks` | 一覧 |

```json
{
  "name": "kanflow/work-item",
  "status": "completed",
  "conclusion": "failure",
  "summary": "リンク先の PBI-123 が Ready ではありません（Not Ready）",
  "details_url": "https://<kanflow>/...",
  "annotations": []
}
```

- `status` は `queued` / `in_progress` / `completed`。`conclusion` は `success` / `neutral` /
  `failure` / `error` / `action_required`。
- チェックの名前は提供者ごとに名前空間を分ける（`ci/…`、`forge/…`、`kanflow/…`）。
  サービスアカウントは自分の名前空間にしか書き込めない。
- 保護ブランチのルールで、必須にするチェックを名前で指定する。

> **実装（M3 C1、2026-11-03、ADR-0024「実装で決めたこと（C1）」、`docs/api/checks.md`）**: 上の表から変えたところ —
> **PATCH は無い**。同じコミット・同じ名前の `POST /projects/{id}/commits/{sha}/checks` が 1 行を上書きする（`id` は変わらず `revision`
> が増える）。名前空間の割り当ては管理者が **プロジェクトごとに** `PUT /api/v1/admin/service-accounts/{id}/check-grants/{project_id}/{ci|kanflow}`
> で行い、割り当てられたサービスアカウントが **そのプロジェクトの Developer 以上のメンバーのとき** だけ書ける。`forge/` は HTTP から誰も書けず（X2）、
> `ext/` は C1 では誰も書けない。kanflow の `kanflow/work-item` はこの API で報告する（`kanflow` の名前空間を kanflow のサービスアカウントに
> 割り当てる）。`check.completed` は結論が変わった報告だけが出す。

### 5.5 Webhook（forge → kanflow ほか）

> **改訂あり（ADR-0016、2026-10-27）**: 末尾の「11. ADR-0016 による改訂」が優先する。

**イベントの種類**: §5.8 の全量と同じ（Webhook とイベントの履歴 API は同じイベントを届ける）。主なもの: `push`、`merge_request.opened|updated|approved|merged|closed|reopened`、
`review.submitted`、`check.completed`、`pipeline.started|succeeded|failed`、
`deployment.started|succeeded|failed`、`tag.created`、`work_item.linked|unlinked`。

**共通の形式**

```json
{
  "id": "evt_01J…",
  "type": "merge_request.merged",
  "occurred_at": "2026-10-26T10:15:00+09:00",
  "project": { "id": "prj_…", "path": "app/portal" },
  "actor": { "id": "usr_…", "email": "dev@example.internal", "via": null },
  "work_items": [{ "provider": "kanflow", "project_id": "<kanflow のプロジェクト ID>", "ref": "PBI-123" }],
  "data": { "iid": 87, "target_branch": "main", "merge_commit_sha": "…" }
}
```

| 項目 | 方針 |
|---|---|
| 署名 | `Forge-Signature: t=<unix秒>,v1=<HMAC-SHA256(secret, t + "." + body)>`。受信側は 5 分を超えて古いものを拒否する（再送攻撃の対策） |
| ヘッダ | `Forge-Event`（種類）、`Forge-Delivery`（配信 ID。受信側の重複排除に使う） |
| 配信 | worker が Outbox から送る。タイムアウト 10 秒、指数バックオフで最大 24 時間再試行し、それでも失敗したらデッドレターに入れて `FG-INT-xxxx` を記録する |
| 履歴 | 配信履歴の閲覧と、手動での再送 API（`POST /hooks/{id}/deliveries/{id}/redeliver`） |
| 順序 | 順序は保証しない。受信側は `occurred_at` と、必要なら API で最新の状態を確認する |

### 5.6 kanflow → forge のイベント

kanflow で PBI の受入基準や状態が変わったら、forge に通知してもらう
（受入基準の AI 照合のやり直しと、作業項目チェックの更新に使う）。

| メソッド | パス | 内容 |
|---|---|---|
| `POST` | `/api/v1/integrations/{id}/events` | kanflow からのイベントの受信（`work_item.updated`、`sprint.started|completed`、`release.updated`）。署名の方式は §5.5 と同じ |

### 5.7 イベントの履歴 API（定期取得でも取りこぼさない）

> **改訂あり（ADR-0016、2026-10-27）**: 末尾の「11. ADR-0016 による改訂」が優先する。

kanflow は現在、GitLab を **定期的に取得する** 方式で連携しており、**MR を処理した後
（マージ・クローズ後）は取得できない** という問題がある（§8.2）。forge はこれを、
定期取得のままでも取りこぼしが起きない API で解決する。Webhook（§5.5）は受信口を
作れる連携先のための選択肢とし、**kanflow には第一にこの API を使ってもらう。**

| メソッド | パス | 内容 |
|---|---|---|
| `GET` | `/api/v1/integrations/{id}/events?after=<cursor>&limit=100` | 連携に関係するイベントを、発生順に、カーソルの続きから返す |

```json
{
  "events": [
    { "cursor": "c_000981", "id": "evt_…", "type": "merge_request.merged",
      "occurred_at": "2026-10-26T10:15:00+09:00",
      "work_items": [{ "provider": "kanflow", "project_id": "<kanflow のプロジェクト ID>", "ref": "PBI-123" }],
      "data": { "project": "app/portal", "iid": 87, "title": "…", "merged_by": "dev@example.internal",
                "source_branch": "feature/PBI-123-login-form", "url": "…" } }
  ],
  "next_cursor": "c_000981",
  "has_more": false
}
```

| 約束 | 内容 |
|---|---|
| **取りこぼしがない** | イベントは Outbox（`01` §4.2）に、状態の変更と同じトランザクションで書かれる。カーソルは単調に増え、欠番を返さない |
| **何度読んでも同じ** | 同じカーソルからは同じイベントが返る。kanflow は処理が終わってからカーソルを保存すればよい（途中で落ちても読み直せる） |
| **対象を絞る** | 連携に結びついたプロジェクトで、作業項目にリンクしているイベントだけを返す（サービスアカウントの権限の範囲内） |
| **保持期間** | 90 日（設定可能）。保持期間より古いカーソルを指定したら `410 Gone` と `FG-INT-0007` を返す（黙って途中から返さない）。kanflow は開発状況 API（§5.2）で全体を取り直す |
| **リンクは消えない** | 作業項目とのリンクは、検出した時点で forge が保存する。**ブランチが削除されても、MR がマージ・クローズされても、リンクと履歴は残る** |

### 5.8 フル連携 — kanflow に届けるイベントの全量

現在の連携では **クローズした（マージせずに閉じた）MR が kanflow に出ない**（§8.2）。
forge では「どの状態の変化を届けるか」を連携の契約として列挙し、**列挙したすべての変化を
例外なくイベントにする**。ここにない変化は届かない、ということも契約の一部にする。

**MR のライフサイクル**

```
           ┌────────── reopened ──────────┐
           ▼                              │
 opened ─▶ open（draft ⇄ ready）─┬─▶ merged（終端）
           │  updated / pushed   │
           │  review_requested   └─▶ closed（マージせずに閉じた）
           │  approved / unapproved
           │  commented / thread_resolved
```

| イベント | いつ | kanflow での表示（例） | kanflow への影響（F-8。バインディングの設定で変更可） |
|---|---|---|---|
| `merge_request.opened` | MR が作られた | 「MR 作成」 | タスクを `in_progress` に |
| `merge_request.draft_changed` | ドラフト ⇄ レビュー可 | 「レビュー可になった」 | — |
| `merge_request.pushed` | ソースブランチに新しいコミット | MR の下にコミットを追加 | — |
| `merge_request.updated` | タイトル・説明・対象ブランチの変更 | 表示の更新 | **参照が増減したら `work_item.linked` / `unlinked` も出す** |
| `merge_request.review_requested` | レビュアーの指定 | 「レビュー依頼: ○○」 | — |
| `merge_request.approved` / `unapproved` | 承認・承認の取り消し | 「承認 1/2」 | — |
| `merge_request.commented` | コメント・スレッドの解決 | 件数のみ（本文は forge へのリンク） | — |
| `merge_request.merged` | マージされた | 「マージ済み」 | タスクを `done` の候補に |
| **`merge_request.closed`** | **マージせずに閉じた** | **「クローズ（未マージ）」と、閉じた人・理由** | **タスクを `done` にしない。** そのタスクに開いている MR が他にないときは「MR なし」と表示する |
| `merge_request.reopened` | 閉じた MR を開き直した | 「再オープン」 | `opened` と同じ扱い |
| `merge_request.source_branch_deleted` | マージやクローズ後のブランチの削除 | 表示しない（記録のみ） | — |
| `merge_request.conflict_detected` / `conflict_resolved` | 対象ブランチとの衝突の発生・解消（`04` §2） | 「衝突あり」 | — |
| `merge_request.conflict_predicted` | 開いている別の MR と衝突する見込み（`04` C-2） | 「!88 と衝突の見込み」 | 両方の PBI に表示 |

**MR 以外**

| 分類 | イベント |
|---|---|
| ブランチ | `branch.created`（参照を含むブランチが作られた）、`branch.deleted`、`push`（MR のないブランチへの push） |
| コミット | `commit.linked`（参照を含むコミットが既定ブランチに入った。main の取り込みだけのマージは除外、§8.3 O-4） |
| チェック | `check.completed`（CI、AI レビュー、受入基準の照合。結論が変わったときだけ） |
| パイプライン | `pipeline.started`、`pipeline.succeeded`、`pipeline.failed`、`pipeline.canceled` |
| デプロイ | `deployment.started`、`deployment.succeeded`、`deployment.failed`、`deployment.rolled_back` |
| タグ・リリース | `tag.created`（F-10 でリリースと対応づける） |
| リンク | `work_item.linked`、`work_item.unlinked`（手動の付け外し、タイトルの編集による増減） |

**フル連携の約束**

| 約束 | 内容 |
|---|---|
| 状態の網羅 | MR の状態の遷移（上の図）のすべての矢印に、ちょうど 1 つのイベントが対応する。**遷移の一覧から自動でテストを作り**、イベントが出ない遷移があればテストが落ちる |
| 終端の状態も届く | `merged` と `closed` はどちらも終端の状態として必ず届き、その後もリンクと履歴は残る |
| 今の状態も取れる | イベントの履歴（§5.7）とは別に、開発状況 API（§5.2）は **開いている・マージ済み・クローズの MR をすべて** 状態付きで返す（`?state=all` が既定） |
| 追加は後方互換 | イベントの種類を増やしても、v1 のまま。kanflow は知らない種類を読み飛ばせばよい |
| 段階 | MR・ブランチ・コミット・リンクは第 1 段（M3）、パイプライン・デプロイは第 2 段（M4）、AI 系のチェックは第 3 段（M5） |

### 5.9 マージ状況のリアルタイム表示（2026-10-30 追加）

**ユーザーの要望**: 「マージされていったものは、リアルタイムで kanflow 側のプロジェクトに流していって見られるようにする。警告などを含めて」。
自動マージ（`04` M-5）と危険の検査（`04` M-6）で、人の手を介さずにマージが進むようになるため、kanflow のプロジェクトで **何がいつ、どの方式で
マージされ、何が警告付きで止まっているか** をすぐ見られることを必須にする。

| 項目 | 方針 |
|---|---|
| 届け方 | **Webhook（§5.5）で数秒以内に押し出す**。取りこぼしは §5.7 のイベントの履歴をカーソルで読んで埋める（両方とも同じイベント）。kanflow は Webhook を受けたら画面に即時に反映し、定期取得は補助に下げる |
| 届けるイベント | §5.8 の MR の全量に加えて: `merge_request.auto_merged`（方式・通った条件・キューでの位置・マージ結果のパイプライン）、`merge_request.risk_flagged`（`warn` / `stop`、分類、理由、根拠のファイルと行）、`merge_request.auto_merge_stopped`（止めた理由）、`merge_request.risk_acknowledged`（人間が警告を読んで解除した。誰が・どの警告を）、`merge_request.autofix.*`（AI の自動修正の開始・コミット・結果）、`merge_queue.paused|resumed`（緊急停止） |
| kanflow での見え方 | プロジェクトに「マージの流れ」（時系列。自動・人・予約の区別、警告の印）を出す。PBI の「開発」タブにも同じ内容を出す。**`stop` は目立つ警告として出し、誰の判断待ちかを示す**（Maintainer への通知） |
| 設定 | **リポジトリと kanflow のプロジェクトを結びつけたら、追加の設定なしで届く**（連携の設定は簡略に、のユーザーの方針）。Webhook の宛先と署名の鍵は、結びつけの操作の中で自動で登録する |
| 個人情報 | 警告の本文には、根拠の **ファイルと行の位置と分類** だけを載せ、差分に含まれる個人情報らしき値そのものは載せない |
| 段階 | M3: MR の全量と `risk_flagged`（決定的な規則）。M4: `auto_merged`・`auto_merge_stopped`・`autofix.*`・`merge_queue.*`。M5: AI の層の `risk_flagged` |
| kanflow 側の改修 | Webhook の受信口（署名の検証、`Forge-Delivery` での重複排除）と「マージの流れ」の画面。今の kanflow は Webhook の受信がない（§8 の K-5）ので、第 1 段の改修に加える |

---

## 6. LLM の道具の提供（F-18）

kanflow のチャットは、JSON Schema で宣言した道具をサーバー側のハンドラで実行する方式。
forge はこれと同じ形の **読み取り専用の道具** を提供する。

| メソッド | パス | 内容 |
|---|---|---|
| `GET` | `/api/v1/ai-tools` | 道具の一覧（名前、説明、JSON Schema） |
| `POST` | `/api/v1/ai-tools/{name}/invoke` | 道具の実行（代理実行のヘッダで、利用者の権限の範囲に限る） |

| 道具 | 答えられる質問の例 |
|---|---|
| `get_work_item_dev_status` | 「PBI-123 の開発はどこまで進んでる？」 |
| `list_failing_pipelines` | 「今のスプリントで失敗しているパイプラインは？」 |
| `get_flow_metrics` | 「レビュー待ちが長いのはどのプロジェクト？」 |
| `list_open_merge_requests` | 「承認待ちの MR は？」 |
| `get_recent_deployments` | 「先週、本番に何をリリースした？」 |

- kanflow の方針（道具の数を絞る、数値は道具が返し LLM は計算しない、結果に `as_of` を付ける、
  一覧には上限を設ける）に合わせる。
- 将来は同じ道具を MCP サーバーとしても公開する（`01` §3.8 の運用 API / MCP と共通化する）。

---

## 7. 段階ごとの実装範囲

| 段階 | forge 側 | kanflow 側（§8 の確認結果によって変わる） |
|---|---|---|
| **第 1 段（M3）** | **既存の「開発」タブとの互換（§8.1）**、**イベントの履歴 API（§5.7）と、消えないリンク**、`WorkItemProvider`、参照の検出、バインディング、**フル連携（§5.8）の MR・ブランチ・コミット・リンク**、F-1〜F-3、F-5、F-8、F-16、F-21〜F-23、F-29、Webhook、Checks API、サービスアカウントと代理実行 | 互換の段階では接続先の変更のみ。その後、連携 API（§4.2）、イベントの履歴の取得への切り替え、「開発」タブの拡張（クローズの表示を含む）、ブランチと MR を作るボタン、作業項目チェックの登録、自分のタスクへのレビュー依頼の表示 |
| **第 2 段（M4）** | F-6、F-9、F-10、F-14、F-24、F-26〜F-28、F-30、F-32、F-34、パイプラインとデプロイのイベント | 完了の候補の表示、リリースの更新、振り返りへの指標の表示、MR セットの表示、カレンダーへの表示 |
| **第 3 段（M5）** | F-4、F-7、F-11〜F-13、F-17〜F-20、F-25、F-31、F-33、F-35、AI の道具 | チャットへの forge の道具の追加、下書きの確認の画面 |
| **第 4 段（M7）** | F-15 | `referenceDoc` を~~文書ポータルの参照~~ リポジトリ内の仕様の参照に対応させる（2026-11-01 読み替え） |

---

## 8. kanflow 側の前提

下の表は、ローカルのスナップショット（2026-07-16）から読み取った内容である。**最新版（`fd680d3`、2026-10-29 にこの PC へ取得）で
確かめた結果を §8.4 にまとめた。** 表と §8.4 が食い違う場合は §8.4 が正しい。

| # | 項目 | スナップショットでの状況 | 連携に必要なこと |
|---|---|---|---|
| K-1 | プロジェクトの短いキー | 見当たらない | **不要になった**。参照は既存の `PBI-123` の形式で、プロジェクトはバインディングで決める（§2） |
| K-2 | PBI の連番 | あり（`displayId`） | そのまま使う |
| K-3 | タスクの連番 | 見当たらない | PBI 内の連番（`PBI-123.2`） |
| K-4 | 外部向けの API とトークン | 見当たらない（NextAuth の Credentials 認証のみ） | 連携用のトークンと `/api/integration/v1` |
| K-5 | Webhook の送信と受信 | 見当たらない | forge からの受信（署名の検証）と、forge への送信 |
| K-6 | 受入基準の形式 | 1 つのテキスト（`acceptanceCriteria`） | 項目ごとの配列で返す（アダプタで分割してもよい） |
| K-7 | ユーザーの突き合わせ | `email`、`employeeNumber` がある | ~~forge と同じ email を使う~~ → **社員番号（`employeeNumber`）で突き合わせる**（2026-11-02 計画 11 で改訂。ADR-0021） |
| K-8 | ローカル AI | Ollama、ツール呼び出し方式（ファイル 2 本 + 分析 6 本）。モデルは qwen3.8 27B（ユーザー確認済み） | forge の道具を追加する口と、GPU を共用するときの同時実行の調整 |
| K-9 | Git 連携 | **最新版では実装済み（ユーザー確認、2026-10-26）**: ブランチ名に PBI 番号を入れると（例: `feature/PBI-123-login-form`）、PBI の「開発」タブに MR が表示され、通知と履歴が記録される。**GitLab を定期的に取得する方式**。MR の処理後は取得できない問題がある（§8.2）。スナップショットには含まれていない | §8.1 の互換方式で、forge に移っても「開発」タブが動き続けるようにし、§5.7 で取りこぼしを解消する |

### 8.1 既存の「開発」タブとの互換（移行の方針）

> **2026-11-02 計画 11 で改訂**: **GitLab 互換の API は作らない**（下の表の「互換」と「整理」の段階、表の下の互換の範囲の 3 項目はやめる）。kanflow は既に `DevSource` の抽象を持つ（kanflow v2 の `app/src/services/git/dev-source.ts`）ので、kanflow の GitStationSource（provider `gitstation`、計画 11 の K3）がイベントの履歴 API（§5.7）と開発状況 API（§5.2）を直接読む。作る量と攻撃面が減る（計画 11 §0.3-2、§10 Q13 で利用者が承認）。

kanflow はすでに GitLab と連携しているため、forge は **その連携を壊さずに置き換え、
そのうえで拡張する** 順に進める。

| 段階 | 内容 |
|---|---|
| **互換（第 1 段の最初）** | 既存の連携が定期取得している GitLab の API のうち、kanflow が使っているものを forge でも提供する。kanflow 側は接続先の URL とトークンを変えるだけで、「開発」タブが動き続ける。**移行の日に kanflow の改修を必要としない**。ただし、この段階では §8.2 の取りこぼしは残る |
| **取りこぼしの解消（第 1 段）** | kanflow の取得処理を、イベントの履歴 API（§5.7）をカーソルで読む方式に切り替える。**kanflow 側の改修はこの部分だけ**で、定期取得という仕組みはそのまま使える |
| **拡張（第 1 段〜）** | forge の契約（§4、§5）に沿った情報を追加で提供する。チェックの結果、AI レビューの要約、受入基準の照合結果、デプロイの状況などを「開発」タブに出せるようにする |
| **整理（第 2 段以降）** | 互換用の口を使う箇所がなくなったら、互換方式を廃止する時期を決める |

- 互換のために提供する範囲は、**kanflow が実際に使っている部分だけ** に限る
  （GitLab の API 全体を再現することはしない）。
- 互換の口も、認可の単一判定点、エラーコード、監査ログの対象にする。
- 互換の範囲を決めるには、最新の kanflow の連携部分のコードを読む必要がある（§10-1）。

### 8.2 現在の連携の問題 — MR の処理後に取得できない

| 項目 | 内容 |
|---|---|
| 症状 | **クローズした（マージせずに閉じた）MR が「開発」タブに出ない**（ユーザーからの報告、2026-10-26）。マージ済みの MR は表示される（§8.3） |
| 原因の仮説 | ~~定期取得が「開いている MR」と「マージ済みの MR」だけを対象にしている~~ → **最新のコードで否定された**（`state=all` で取得し、行を消さない）。本当の原因の候補は §8.4 の「取りこぼしの原因」を参照 |
| 構造上の原因 | いずれの仮説でも、**「今の状態」を取りに行く方式は、取得と取得の間に起きた変化を取りこぼす** |
| forge での解決 | (1) **フル連携（§5.8）**: クローズを含むすべての状態の変化をイベントにする。(2) 状態ではなく **イベントの履歴** をカーソルで読ませる（§5.7）。(3) リンクを検出した時点で保存し、ブランチが削除されても消さない。(4) 開発状況 API（§5.2）は、開いている・マージ済み・クローズの MR をすべて返す |
| 回帰テスト（M3 で作る） | **マージせずにクローズした MR の `merge_request.closed` が返り、開発状況 API にも「クローズ」で出ること**／クローズ → 再オープン → マージが順に返ること／「ブランチを削除するマージ」のあとでもリンクとイベントが取得できること／取得の間隔中に「開く → クローズ」が起きても両方のイベントが返ること／保持期間を過ぎたカーソルは 410 になること |
| 移行の手当て | GitLab 時代に取りこぼした過去の MR は、forge に移行するときに Git の履歴（マージコミットとブランチ名）から復元し、イベントとして取り込めるか検討する |

### 8.3 現在の「開発」タブの表示から分かること

ユーザーから共有された「最近の動き」（1 つの PBI に関する約 15 件、2026-10-26）を調べた結果。

| # | 観察 | forge での対応 |
|---|---|---|
| O-1 | 参照の書き方が複数ある（ブランチ名の途中の小文字 `pbi-43`、MR タイトルの `(PBI #43)`） | §2 の検出規則。実際の書き方をテストケースにする |
| O-2 | **同じマージコミットが 2 回ずつ表示されている** | すべてのイベントに一意の ID を付け、同じコミットは `(リポジトリ, SHA)` で 1 件にまとめる。§5.7 のイベントの履歴は、同じ事実を 2 回返さない |
| O-3 | MR と、そのマージコミットが別の項目として並ぶ（MR 1 件につき 3 行） | **MR を表示の単位にし、コミットは MR の下にまとめる**。開発状況 API（§5.2）とイベントに `merge_request` との関係を持たせ、kanflow 側でまとめて表示できるようにする |
| O-4 | main を取り込んだだけのマージコミット（`Merge remote-tracking branch 'origin/main' into …`）が表示される | 既定ではイベントにしない（main からの取り込みは作業の進捗ではないため）。設定で表示もできるようにする |
| O-5 | 1 つの PBI に複数のリポジトリが関わる | 想定どおり。バインディング（§2）で、kanflow のプロジェクト 1 つに forge のプロジェクトを複数結びつける |
| O-6 | チェックの結果が出る MR と出ない MR がある（CI がないリポジトリ） | チェックがない場合は「チェックなし」と明示し、成功と区別する |
| O-7 | MR のタイトルが日本語・英語・インドネシア語で混在する | F-20（多言語の要約）。「開発」タブに、利用者の言語での要約を表示できるようにする |
| O-8 | 時刻が「4 日前」のような相対表示のみ | API は絶対時刻（タイムゾーン付き）で返す。表示は kanflow の判断 |

### 8.4 最新の kanflow で確かめた結果（2026-10-29、`fd680d3`）

最新のソースを読んで確かめた（読むだけで、動かしてはいない）。パスは `D:\app\kanflow\app` からの相対パス。

| # | 結果 | 根拠 |
|---|---|---|
| K-1 | 短いプロジェクトキーは今もない。PBI のキーは `PBI-<n>` の固定の形 | `prisma/schema.prisma:268-300`、`src/lib/git/pbi-keys.ts:21-23` |
| K-2 | `displayId` はプロジェクトごとの整数。採番は「今の最大 + 1」で、**原子的でない**（同時作成で重複しうる） | `schema.prisma:519,557`、`src/services/backlog/backlog.repository.ts:51-53` |
| K-3 | タスク（`SprintBacklogItem`）に連番はない（cuid だけ）。次のスプリントへ複製される（`carriedFromId`） | `schema.prisma:720-751` |
| K-4 | **外部 API がある**: 読み取り専用の `/api/v1`（`Authorization: Bearer kfl_...` の個人トークン、SHA-256 で保存、スコープは `read` だけ）。me、projects、backlog、sprints、plan、releases、activity。ほかに `INTERNAL_API_TOKEN` で守る `/api/internal/ai-busy` | `schema.prisma:1189-1218`、`src/app/api/v1/_lib/v1-route.ts:10-21`、`src/services/api-tokens/api-token-auth.ts:128-130` |
| K-5 | Webhook は送信も受信もない（GitLab から社内 LAN へ届かないため） | `src/lib/git/poller.ts:8`、`docs/operations/git-integration.md:24-27` |
| K-6 | 受入基準は 1 つのテキスト。AI は `- ` で始まる 3〜5 行を作る | `schema.prisma:524`、`.../ai/generate-pbi-field/route.ts:35-39` |
| K-7 | `email`（一意）、`employeeNumber`（一意、任意）、`department` | `schema.prisma:13,23-24` |
| K-8 | モデルは `qwen3.8:27b-q4_K_M`（翻訳・分析は別設定可）、画像は `qwen2.5vl:7b`。同時実行は 1 プロセス 2 件まで、利用者の要求を優先、プロセスをまたぐ調停あり（Ollama は `NUM_PARALLEL=2`）。道具は **約 30 本**（分析、履歴、計画、リポジトリの知識、提案系の `propose_*` など）。提案は書き込まず、承認したときに利用者のセッションで通常の API を呼ぶ。道具は振り分け表と道具パックで追加できる | `src/lib/ollama.ts:22,35-38`、`src/lib/ollama/config.ts:16`、`src/lib/ai-gate/*`、`chat-tools.ts:133`、`proposal-tools.ts:32-112` |
| K-9 | 下の「GitLab 連携の実装」を参照 | — |

**GitLab 連携の実装**
- 場所: `src/lib/git/{gitlab-client,poller,pbi-keys,repo-url}.ts`、`src/services/git/*`、`src/app/api/projects/[projectId]/git/*`、`src/components/git-dev/*`（「開発」タブ）。
- 取得: `GIT_SYNC_INTERVAL_SEC`（既定 180 秒、最小 60 秒）ごと。重ねて走らない。手動の「今すぐ同期」は 20 秒に 1 回まで。
- 読むもの: MR（`state=all`、`scope=all`、`updated_after = カーソル - 5 分`）、カーソル以降の全ブランチのコミット、名前に "pbi" を含むブランチ。初回は 30 日前から。
- 突き合わせ: 正規表現 `/(?<![a-z0-9])pbi[-_ ]?(\d{1,7})(?![0-9])/gi`。MR はタイトルとソースブランチだけを見る（説明文は見ない）。コミットはメッセージ全体を見る。
- 保存: `GitIntegration`（トークンは AES-GCM で封印、`autoCompleteOnMerge`）、`GitRepository`（URL、`apiBase`、`externalId`、`syncCursor`、リポジトリごとのトークン、AI の知識用の列）、`GitLink`（リポジトリ・種類・参照・PBI ごとに 1 行。状態、パイプライン、`mergedAt`）、`GitRelease`、`RepoChunk`。
- 通知と履歴: パイプラインの失敗をタスクの担当者へ通知（`git_pipeline_failed`）。`autoCompleteOnMerge` が有効なら、PBI の MR がすべてマージされたときに進行中のタスクを完了にする（履歴の実行者は「GitLab」）。
- MR の行は更新するだけで消さない（消えるのはブランチの行だけ）。
- 設定: トークンはプロジェクトごと（リポジトリごとに上書き可）。`GIT_ALLOWED_HOSTS` で接続先のホストを制限する。
- **抽象化はない**: 唯一の差し替え口は `ClientFactory` の型（`git-sync.ts:29`）で、具体的な `GitLabClient` を返す。
- kanflow が呼ぶ GitLab の API（§8.1 の互換の範囲）: `GET /projects/:id`、`/merge_requests`（一覧と 1 件。`head_pipeline` のため）、`/repository/{branches,commits,tags,tree,compare,files/:path/raw}`、`/releases`（`gitlab-client.ts:184-219`）。

**AI の流れ（kanflow 側）**: アイスボックスから PBI の下書きを作る、項目ごとの生成、INVEST のレビュー、チャットの `propose_pbi` / `propose_task_split`。自律エージェントは報告を作るだけ。**コードの生成、MR の作成、GitLab への書き込みはない**。リポジトリは AI の参考資料として読むだけ。

**取りこぼしの原因（§8.2 の訂正。本番では未確認）**
1. 正規表現が `PBI #43` に一致しない（`#` があるため）。O-1 で見たタイトルの書き方そのものなので、ブランチ名に番号がない MR はつながらない。
2. 取得の上限が MR 5 ページ × 100 件、コミット 3 ページで、古い順に並べている。それなのに、取得のたびに `syncCursor` を「今」にするため、上限を超えた分は **二度と取得されない**（`gitlab-client.ts:186,205`、`git-sync.ts:74`）。

**本書の設計への影響**
- §5 の外部 API: kanflow の `/api/v1` と同じ形のトークン（Bearer、ハッシュで保存）にそろえると、kanflow 側の実装を流用しやすい。
- §6（F-18、LLM の道具）: kanflow の道具の振り分け表と道具パックに、GitStation の道具を「パック」として足す形にする。提案は書き込まず、承認で実行する、という kanflow の原則に合わせる。
- §8.1 の互換の範囲は、上の API の一覧に限る。
- O-2（マージコミットが 2 回出る）の原因は、1 つのリポジトリの中では一意キーがあるため未解明。本番の版が `fd680d3` かどうかも未確認。

---

## 9. エラーコード（新しい領域 `INT`）

> **改訂あり（ADR-0016、2026-10-27）**: 末尾の「11. ADR-0016 による改訂」が優先する。

連携の失敗はすべて登録済みのコードで記録する（`errors.toml` への追加は M3 の実装時）。

| コード（仮） | 内容 |
|---|---|
| `FG-INT-0001` | 作業項目プロバイダに接続できない（タイムアウト、接続拒否） |
| `FG-INT-0002` | 作業項目プロバイダが認証を拒否した（トークンの失効など） |
| `FG-INT-0003` | 参照した作業項目が見つからない |
| `FG-INT-0004` | Webhook の配信が再試行の上限に達した（デッドレター） |
| `FG-INT-0005` | 受信したイベントの署名が不正、または古すぎる |
| `FG-INT-0006` | 代理実行の対象ユーザーが forge に存在しない、または権限がない |
| `FG-INT-0007` | イベントの履歴 API に、保持期間より古いカーソルが指定された（410） |

---

## 10. 決定事項

**2026-10-26 決定: 推奨案で確定。**

| # | 項目 | 決定 |
|---|---|---|
| 1 | kanflow の最新状況 | 回答済み: ブランチ名に PBI 番号、定期取得、クローズした MR が出ない。**K-2〜K-8 は M3 の開始時に最新のソースを読んで確認する** |
| 2 | タスクの自動完了 | 既定は「完了の候補」にとどめる。バインディングの設定で自動完了にできる |
| 3 | 作業項目チェック | 既定は助言。保護ブランチの設定で必須にできる |
| 4 | 代理実行 | 当面はサービスアカウント + `Forge-Act-As`（§5.3）。将来 OAuth2 に移る。ADR とセキュリティレビューを必須にする |
| 5 | kanflow 側の改修 | **Claude が作る**。kanflow のリポジトリの手順に従い、forge とは別のコミット・MR にする。着手は M3 |
| 6 | クローズした MR | フル連携（§5.8）で対応する |
| 7 | 追加の便利機能 | F-21〜F-35 は §3.7 の優先度と段階のとおり |

以下は確定前の質問（記録として残す）。

1. **kanflow の最新状況**: §8 の K-1〜K-8 について、最新の kanflow で実装済みのものはありますか？
   特に「開発」タブ（K-9）について、次の 3 点を教えてください。最新のソースをこの PC に取得できれば、こちらで読んで確認します（GitLab は今、503 を返しています）。
   - ~~ブランチ名の形式~~ → **回答済み**: PBI 番号を含める（`feature/PBI-123-login-form`、実例では `fix/L2-pbi-43-…`）
   - ~~GitLab からの受け取り方~~ → **回答済み**: 定期取得
   - ~~記録されるイベント~~ → **回答済み**: MR（状態、チェック結果）とコミット（§8.3）
2. **タスクの自動完了**: MR をマージしたとき、タスクを自動で `done` にしますか？ それとも「完了の候補」にとどめますか？
3. **作業項目チェックを必須にするか**: 「Ready の PBI にリンクしていない MR はマージできない」を、既定で必須にしますか？
4. **代理実行の方式**: 当面はサービスアカウント + `Forge-Act-As`（§5.3）で始め、後で OAuth2 に移る方針で良いですか？
5. **kanflow 側の改修の担当**: kanflow 側のアダプタ（§4.2、§5.6）も Claude が作りますか？ その場合、kanflow のリポジトリで作業する手順を決めます。
6. ~~「処理後に取得できない」場面~~ → **回答済み**: クローズした MR が出ない。フル連携（§5.8）で対応する。
7. **追加の便利機能（§3.7）の優先度**: F-21〜F-35 の優先度と段階は案です。特に欲しいもの、不要なものがあれば教えてください。

---

## 11. ADR-0016 による改訂（2026-10-27）

ADR-0016（ドメインイベントの Outbox・イベントの履歴・監査ログ）と ADR-0018（DB のロールと監査の封印）の受理に伴う、§5.5・§5.7・§9 の改訂。
**矛盾する箇所はこの節が優先する。** 詳細な仕様は ADR-0016 §5・§7・§8 にある。

### 11.1 §5.5 Webhook と §5.8 のイベント名

| 項目 | 改訂 |
|---|---|
| イベント名 | `push` は **`repository.pushed`** に改名する（§5.8 の `push`（MR のないブランチへの push）も同じ）。名前は `<集約>.<過去形の動詞>` で 2〜4 段。`merge_request.autofix.applied` のような 3 段も可 |
| `repository.pushed` の大きさ | 1 回の push に 1 件。ref の更新は最大 100 件 + `total_refs`、コミットは ref ごとに 20 件 + `total_commits`。超えた分は `refs_truncated: true` で明示し、受け手は API で取る（黙って切り詰めない）。payload は 64 KiB まで |
| 署名 | `Forge-Signature: t=<unix秒>,v1=<HMAC-SHA256(secret, t + "." + delivery_id + "." + body)>`。`delivery_id` は `Forge-Delivery` ヘッダと同じ値。`t` は再試行のたびに作り直す。秘密の入れ替えの 24 時間は新旧 2 つの `v1` を付ける。受信側は 5 分を超えて古いものを拒否する |
| `actor` | 例から `email` を除く（payload に email は入れない）。**`user_email` スコープを持つ連携にだけ**、読み取りの時点で `actor.email` を足す（**kanflow の連携には与える**、ユーザー決定 2026-10-27）。`actor.via` は必ず出す（代理実行は kanflow）。外部向けの ID は不透明な文字列（`prj_…`、`usr_…`、`evt_…`）。`project.path`・MR のタイトル・ブランチ名・表示名は、その時点の表示用のスナップショット |
| 送り先 | 運用者の許可リスト（`webhook.allowed_targets`）に載せたホストだけ。**既定は空**なので、登録するまで Webhook は配れない。`https` だけ。ループバック・リンクローカル・メタデータなどは常に拒否 |
| 種類ごとの可視性 | Webhook に出せる既定の種類は `integration` の分類（`merge_request.*`、`repository.pushed`、`branch.*`、`tag.created`、`pipeline.*`、`check.*`、`work_item.*`、`commit.linked`。プロジェクトの Reporter 以上）。`member.*`・`protected_ref.*`・`deployment.*` は種類を明示した Webhook だけ、`token.*` とインスタンス全体のイベントは出さない |
| 無効化 | 50 回続けて失敗するか 24 時間失敗し続けたら自動で無効にする（`FG-INT-0011`） |

### 11.2 §5.7 イベントの履歴 API

- **カーソルは不透明な文字列**（例の `c_000981` は書式の例にすぎず、読み取らない）。連携・`epoch`・見えるイベントの集合（`VisibleSet`）に結びついた AEAD で暗号化した値で、
  別の連携のカーソル・改ざん・書式の誤りは `400`（`FG-INT-0008`）。
- **可視性は読むたびに判定**する。連携に結びついたプロジェクト（最大 200）× イベントの種類の分類を `authorize()` で判定し、連携の `event_types`（許可リスト）で狭める。
  `project_id` のないイベント、`member.*`・`token.*` などは連携に決して出さない。結びつけの解除・非公開化・権限の喪失の後は、新旧どちらのイベントも返さない。
  `Forge-Act-As` は履歴の読み取りには使えない。
- **`GET /integrations/{id}/events/cursor`** は「その連携に見える最後のイベントの位置」を返す。410 からの復旧は、先にこのカーソルを取る → 開発状況 API（`state=all`）で全体を取り直す → 取っておいたカーソルから読む、の順。
- **読み取り**: `limit` は既定 100・最大 500、応答は 2 MiB まで。`has_more` は `next_cursor` の後に見えるイベントが残っているときだけ true。
  見えるイベントが残っていなければ `next_cursor` は先頭まで進む。流量制限は連携ごと（`429`）。少なくとも 1 回の配信なので、kanflow は `id`（`evt_…`）で重複を除く。
- **`410 Gone`（`FG-INT-0007`）の理由**（本文は `reason` だけ。黙って途中から返さない）:

  | `reason` | 意味 |
  |---|---|
  | `retention` | カーソルが保持期間より古い（保持は既定 90 日、最小 7 日） |
  | `epoch_mismatch` | DB の復元・巻き戻しで `epoch` が作り直された |
  | `ahead_of_head` | カーソルが現在の先頭より先を指す |
  | `visible_set_changed` | 結びつけ・所属・ロール・グループの階層・可視性・`event_types` のどれかが変わり、見えなかった間の隙間を飛ばさないため |

- **送出先に届かない間は `503`**: forge は監査の封印の送出先との比較が成功するまで、連携の履歴を `503`（`FG-DB-0012`）で閉じる（ADR-0018 §5）。forge の画面と git の操作は動き続ける。kanflow は 503 を一時的な失敗として再試行する。
- **kanflow → forge の受信（§5.6）**: 本文は 64 KiB まで。署名は `abs(now - t) ≤ 300 秒`（§11.1 と同じ署名の方式）を、監査やジョブを書く前に検証する。
  **存在しない連携の `{id}` と署名の不正は同じ `401`**（`FG-INT-0005`）。重複排除は署名された本文の中のイベント ID（保持 7 日）。

### 11.3 §9 エラーコード

§9 の表を次で置き換え・追加する（`errors.toml` への登録は実装時、テストと同じコミット）。

| コード | 内容 |
|---|---|
| `FG-INT-0004` | Webhook の配信が再試行の上限に達した（デッドレター）。warn |
| `FG-INT-0005`（拡張） | 受信の拒否: 署名の不正・古い `t`・存在しない連携は同じ `401`、大きさの超過は `413`。`reason` はログだけ |
| `FG-INT-0007`（拡張） | 410。`reason` = `retention` / `epoch_mismatch` / `ahead_of_head` / `visible_set_changed` |
| `FG-INT-0008` | カーソルの書式・AEAD・別の連携の誤り（400）。値は出さない |
| `FG-INT-0009` | 連携が長く読みに来ない、または遅れが保持期間の 50 % を超えた（M3）。warn |
| `FG-INT-0010` | Webhook の送り先が許可リスト外・常に拒否の範囲・userinfo、または作成者の権限の喪失（400）。理由はログだけ |
| `FG-INT-0011` | Webhook を連続の失敗で自動で無効にした。warn |
| `FG-INT-0012` | 連携の結びつけ（200）・Webhook（20）の上限（409） |
| `FG-DB-0012`（参考） | 監査の封印の送出先に届かない・比較ができない間、連携の履歴は `503`（ADR-0018） |

## 12. `06` による改訂（2026-10-29）

`06-ai-driven-dev-environment.md` の決定（§7.1 の D-1〜D-7）を受けて、次を改める。

- **kanflow 側の改修の範囲を広げる**（§8.1 の「互換 + 取りこぼしの解消」に加えて）:
  - `/api/v1` に書き込みのスコープ `write:dev` を足す（作業の宣言、進捗のコメント、MR へのリンク）。状態を大きく変える操作は、kanflow の原則どおり提案として出し、人が承認する。
  - 受入基準を Given-When-Then の項目に分け、編集しても変わらない ID（`PBI-123/AC-2`）を付ける（D-7。§8 の K-6 の扱いを置き換える）。
  - PBI に機密の印を付け、印の付いた PBI は Claude 向けの MCP に返さない（D-5）。
  - 取りこぼしの 2 件（§8.4）を、GitStation への移行を待たずに直す。
- **これらは第 0 段として GitLab のまま進める**（D-3）。kanflow の Git 連携は、GitLab 用と GitStation 用を差し替えられる薄い層にする（今の `ClientFactory` を広げる）。
- **kanflow はプロジェクトごとに、GitLab と GitStation のどちらか一方だけを読む**（D-2、D-4）。GitStation に移ったリポジトリでは、GitLab はミラー（保険）なので読まない。両方を読むと、同じコミットと MR が二重に表示される。
- **サーバー側の AI は Qwen3.8 27B だけ**（D-1）。§6 の道具の提供は Qwen が使うものであり、Claude は開発者の PC から MCP で使う。

---

## 13. 連携の実装の順序（2026-10-30、クラウドのセッション。ユーザーは推奨案で進めることを指示）

planner がこの時点の両方のコードを確かめた結果（kanflow `81dca6a`、GitStation `claude/brave-cray-w62c35`）:

- §8.4 の取りこぼし 2 件は **まだある**（`pbi-keys.ts:6`、`gitlab-client.ts` の `paged()`、`git-sync.ts:74`）。「クローズした MR が出ない」は表示の不具合ではなく、この 2 件の結果（`git-format.ts` は `closed` を表示し、MR の行は消さない）。
- ブランチの行は、ブランチが消えると消える（`pruneBranches`）。パイプラインの取得の失敗はログなしで捨てられている。
- `write:dev` はまだない（kanflow のスコープは read / backlog / sprint / task / comment / icebox / daily）。
- GitStation 側の前提（管理者の履歴と `…/cursor`、サービスアカウントのトークン、`work_items`、Web の振り分け）はまだない。連携の表を先に作っても、書き手も読み手もない。

**決定（推奨案 B）**: いまは kanflow の第 0 段を GitLab のまま進め、取り込み元を差し替えられる薄い層（`DevSource`）を入れる。GitStation 側の連携の土台（`integrations` / `integration_bindings`、`prove_visible`、FG-INT-0007/0008/0012、権限の行）は、M1 の管理者の履歴とサービスアカウントのトークンができてから作る。kanflow の `GitStationSource` は M3。

| MR（kanflow） | 内容 | 順序 |
|---|---|---|
| K1 `feat/L4-git-pbi-keys` | 検出の正規表現（上の §2）とテストのベクタ | K2 と並列 |
| K2 `feat/L4-git-sync-watermark` | 上限で打ち切ったら位置を進めない、打ち切りとパイプラインの取得の失敗をログに出す | K1 と並列 |
| K3 | 消えたブランチのリンクを `goneAt` で残す（PBI の画面では「削除済み」）、過去 90 日分の再同期（リポジトリごとに 1 回、人が始める） | K1・K2 の後 |
| K4 | `DevSource`（不透明なカーソル）、`GitIntegration.provider`（いまは `gitlab` だけ受け付ける）、プロジェクトごとに 1 つの取り込み元 | K3 の後 |
| K5 | `write:dev` スコープと `/api/v1` の開発のリンク | MCP のステップ 5 の後 |

決定事項（推奨どおり）: MR の説明文からは PBI 番号を拾わない／再同期はリポジトリごとに 1 回、過去 90 日／消えたブランチのリンクは「削除済み」として残す（バッジには数えない）／`write:dev` は MCP のステップ 5 の後。
エラーの領域 `INT` は、エージェントモデルのゲート（`validate-error-registry.js`、`forge-error-contract.md`）に登録済み。`errors.toml` への FG-INT の登録は、土台を作る MR で行う。
