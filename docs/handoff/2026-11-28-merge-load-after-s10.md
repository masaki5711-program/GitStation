# 引き継ぎ: 計画 18 S9・S10 の後のマージの負荷試験（2026-11-28）

計画 18 §S10 の証明「`a-burst` で Windows ≥ 400/分、1 件あたり `lock_wait_ms` + `land_ms` ≤ 15 ms」を、この PC で測った。
`merge_queue.speculation_depth` を 1 と 2 で 1 回ずつ。**製品のコードは変えていない**。負荷試験の道具は 1 か所だけ直した（§4）。データはすべて合成。

結論: **どちらの深さも目標に届かない**。捌く速さは 63.3/分（深さ 1）と 56.3/分（深さ 2）。1 件あたりの `lock_wait_ms` + `land_ms` は 252 / 273 ms で、目標の 15 ms の約 17 倍。
MR の消失・順の入れ替わり・`main` の破損・クラッシュは**無い**（§3）。

## 0. 条件

| 項目 | 値 |
|---|---|
| forge | worktree `D:/APP/GitStation-wt-mload`（`main` 13c60dc7、S9・S10 を含む）の release のビルド（`cargo build --release -p forge-cli`、`embed-ui` なし）。serve 1 つ、worker 1 つ |
| 待ち受け | `127.0.0.1:39181`（使い捨て。3000・28080・試験サーバーには触れていない） |
| DB | 開発の PostgreSQL `forge-dev-postgres-1`（127.0.0.1:55432、PG 16.14）に新しく作った DB `forge_mload`（`ops/db/bootstrap/02`・`03` → `forge db migrate`）。ロールは開発のクラスターの合成のパスワードのまま |
| 設定 | 既定のまま。違いは `[merge_queue] speculation_depth = 1` / `2` だけ（serve の起動ログ `forge.serve.merge_queue_started` で `speculation_depth` を確認）。`doc_batch_max` 32、`workers` 2、train lint on |
| 利用者 | 管理者 `ltadmin`（`forge admin bootstrap-admin --create`）のトークン 1 本 |
| 機械 | Windows 11 Pro、i9-14900K（論理 32）、メモリ 64 GB（空きは最小 17.8 GB）、git 2.53.0.windows.3、Node 25.9.0 |
| 実行 | `ops/loadtest/run-all.sh a-burst`（共有のロック `D:/APP/.cargo-slot.lock` を取り、rustc / nextest / vitest が無いのを待ってから）。2 回の間に serve と worker を止めて設定を替えて起動し直した |

## 1. 結果（`a-burst`、文書 200 本の MR を一度に作り、自動マージだけで流す）

時間は秒。「捌く速さ」は `summary.drain.per_min`（最後の作成の応答から最後のマージまで）。

| 項目 | 深さ 1（TAG `s10d1`） | 深さ 2（TAG `s10d2`） | 目標 |
|---|---|---|---|
| マージ | 200/200 | 200/200 | 200/200 |
| **捌く速さ** | **63.3/分**（188.6 s で 199 件） | **56.3/分**（212.3 s で 199 件） | S7 ≥ 200/分、S10 ≥ 400/分 |
| 全体（最初の作成〜最後のマージ） | 208 s、57.7/分 | 233.5 s、51.4/分 | — |
| 作成→キュー投入 p50 / p95 | 125.2 / 166.4 | 133.7 / 189.1 | S3: p95 ≤ 5 |
| 投入→マージ p50 / p95 | 15.8 / 40.8 | 18.3 / 42.5 | — |
| 作成→マージ p50 / p95 | 138.1 / 202.7 | 159.4 / 223.6 | — |
| MR の作成 p50 / p95（ms） | 2360 / 5983 | 2451 / 5787 | S8: p95 ≤ 100、503 なし |
| 作成の 503 | 0 | 0 | 0 |
| バッチ | 41 個、すべて landed（大きさ 1 が 13、32 が 3） | 36 個、すべて landed（1 が 12、32 が 2） | — |
| **1 件あたり `lock_wait_ms` + `land_ms`**（合計 / 件数） | **251.6 ms** | **272.8 ms** | S10: ≤ 15 ms |
| 同（バッチごと p50 / p95） | 351 / 750 ms | 407 / 749 ms | — |
| `lock_wait_ms` p50 / 最大 | 2 / 5 | 2 / 5 | — |
| `land_ms` 大きさ 1 / 32 の p50 | 529 / 5404 ms | 629 / 4570 ms | — |
| 着地の `git_spawns`（大きさ 1 / 32） | 8 / 101（≈ 1 件 3 回 + 5） | 8 / 101 | S10: ロックの下で起動なし |
| `build_ms` p50 / p95 | 1442 / 9973 | 1523 / 12153 | — |
| train lint `lint_ms` p50 / p95 | 168 / 248 | 209 / 1208 | — |
| 深さ 2 のバッチ（`merge_queue_batches.depth = 2`） | 0 | **0** | — |
| `verdict` / `integrity.ok` | ok / ok | ok / ok | — |

`lock_wait_ms` などは serve のログ `forge.merge_queue.batch_landed` / `batch_built` から集計した（§2 のスクリプト）。

## 2. コマンド

```sh
# worktree とビルド（共有のロックを取ってから、CARGO_INCREMENTAL=0）
git -C D:/APP/git_station/Git worktree add -b docs/ops-merge-load-after-s10 D:/APP/GitStation-wt-mload main
CARGO_TARGET_DIR=D:/APP/gs-target-mload CARGO_BUILD_JOBS=4 CARGO_INCREMENTAL=0 cargo build --release -p forge-cli

# DB（開発のクラスターの中に別の DB）
C="docker exec -i forge-dev-postgres-1 psql -U forge_dev -v ON_ERROR_STOP=1 -q"
$C -d postgres -v dbname=forge_mload -f - < ops/db/bootstrap/02-create-database.sql
$C -d forge_mload -f - < ops/db/bootstrap/03-database-objects.sql
forge --config forge-migrate.toml db migrate            # migrate_url = forge_migrator@127.0.0.1:55432/forge_mload
forge --config forge-d1.toml admin bootstrap-admin --user ltadmin --create --email ltadmin@example.invalid
forge --config forge-d1.toml admin token issue --user ltadmin \
  --scopes api,write_repository,read_repository,merge_execute,admin --expires-in 3d --name loadtest \
  | grep -oE 'fgp_[A-Za-z0-9_]+' > <scratch>/loadtest.token

# forge-dN.toml: [server] bind = "127.0.0.1:39181"、[database] url = forge_app@127.0.0.1:55432/forge_mload、
#   [storage] [api] [audit] [web] は ops/test-env/test-env.mjs と同じ形（鍵は使い捨て）、[merge_queue] speculation_depth = N
forge --config forge-dN.toml serve   # と worker（PowerShell の Start-Process、PID を記録して止めた）

# 測定（深さ 1 → TAG=s10d1、深さ 2 → TAG=s10d2）
export GS_LT_BASE=http://127.0.0.1:39181 GS_LT_USER=ltadmin GS_LT_TOKEN_FILE=<scratch>/loadtest.token \
  GS_LT_OUT=D:/APP/gs-mload-env/out GS_LT_WORK=D:/APP/gs-mload-env/w \
  GS_LT_PG_CONTAINER=forge-dev-postgres-1 GS_LT_PG_USER=forge_dev GS_LT_PG_DB=forge_mload
TAG=s10d1 bash ops/loadtest/run-all.sh a-burst    # run-all rc=0
TAG=s10d2 bash ops/loadtest/run-all.sh a-burst    # run-all rc=0

# 着地の時間: serve のログ（JSON）の forge.merge_queue.batch_landed を集計
#   1 件あたり = Σ(lock_wait_ms + land_ms) / Σ size
```

結果のファイル（リポジトリの外。作業のスクラッチに写しを残し、`D:/APP/gs-mload-env` は消した）: `a-burst-s10d1.json`・`a-burst-s10d2.json`・`samples-*.jsonl`。数字はこの文書の表がすべて。

## 3. 正しさ（バグは見つからない）

- 両方の回で 200/200 がマージ、`main` に無い改訂 0、衝突の印 0、`main` の first-parent 201 コミットで `forge/doc-lint` が success でないもの 0（`missing` 160 / 165 は列車の途中の段で、README の通り欠陥ではない）。
- 順: 着地したバッチの終わりの時刻はバッチの id の順（入れ替わり 0）。古いエントリーが新しいエントリーより後のバッチに入ったもの 0。前のバッチが終わる前に作られたバッチ 0。
- panic・プロセスの停止なし。

## 4. 道具の修正（1 か所）

`ops/loadtest/merge-load.mjs` の DB の読み取りは `docker exec … psql -U postgres` に固定だった。開発の DB（`ops/dev/compose.yml`）の
superuser は `forge_dev` で `postgres` のロールが無いため、環境変数 `GS_LT_PG_USER`（既定 `postgres`、前と同じ）を足した。README に 1 行。

## 5. 見つかったこと

| # | 重さ | 内容 | 証跡 |
|---|---|---|---|
| M1 | 目標未達 | **捌く速さを決めているのは着地ではなく、キューに入るまで**。作成→投入 p50 125〜134 s に対し投入→マージ p50 16〜18 s。キューの生きたエントリーは多くの時間 0〜3 件で、列車は小さい（大きさ 1 が 13 / 12 個）。自動マージは 185 / 177 本の MR で「`forge/doc-lint` を head でもう一度」を頼んでいる（`forge.auto_merge.doc_lint_requested`、`errored=false`） | serve のログ、`summary.create_to_enqueue_s` |
| M2 | 目標未達（S10） | **着地の区間に git の起動が残る**: 大きさ 32 で `git_spawns` 101（1 件 ≈ 3 回）、1 件あたり 252 / 273 ms（目標 ≤ 15 ms）。`lock_wait_ms` は 2 ms で、待ちではなく区間の中の仕事。2026-11-28 の進捗の handoff の「S10: 着地の区間に 1 件あたり 2〜3 の git の起動が残る」と一致 | `forge.merge_queue.batch_landed` |
| M3 | 計画とのずれ | **文書のキューでは深さ 2 に効き目が無い**: 深さ 2 のバッチは 1 つもできない（`depth` はすべて 1）。`forge-core/src/config/merge_queue.rs` の説明の通り「文書のキューは組み立てたその回で着地するので、どの深さでも投機するものが無い」。計画 18 §S9・§S10 の「doc のキューは深さ 2 で組み立てを着地と並べる」（上限 ≈ 500/分の見積もりの前提）は実装されていない。深さ 2 の数字が少し悪いのは揺れの範囲と見る | `merge_queue_batches` の `depth`、serve の起動ログ |
| M4 | 目標未達（S8） | MR の作成 p95 ≈ 6 s（同時 32）。深さ 2 の回では、作成の中の「文書の改訂の記録」が 58 回 5 s で打ち切り（`forge.doc_revision.unavailable`、`FG-WEB-0002 operation=doc_revision timeout_ms=5000`、「one-revision rule is skipped this time」）。深さ 1 の回でも p95 は同じ ≈ 6 s | serve のログ、request_id `5a411820abda458183206bad19c9480b` |
| M5 | 注意 | 深さ 1 の回で、自動マージが deadlock（`FG-DB-0002 reason=deadlock`、`projects.update.lock` と `merge_queue.queue`）で `FG-REVIEW-0028`（alert の符号）を ERROR で 2 回。どちらの MR も後でマージされた（再試行で回復）。worker でも `review.merge_result_record` の deadlock が 5 回（retryable、回復） | request_id `110f2f96f78a4933bc168892ee7b78a9`、`ad7b89254ddf4e4b80c9b4fdd7f83559` |

どれも直していない（依頼の範囲は測定）。M1〜M3 が S10 の目標に届かない理由で、次の手は計画 18 の Q レーンと P レーンで決める。

## 6. 片づけ

- serve / worker は記録した PID だけを止めた。DB `forge_mload` は開発のクラスターに残している（不要なら `DROP DATABASE forge_mload`）。
- `D:/APP/gs-mload-env`（storage、作業ディレクトリ、結果）と `D:/APP/gs-target-mload` は消した。トークンはその DB の中だけのもの。

## 7. 再測定: 重複の除去の後（`main` ff225b8c、2026-11-28 夜）

§0〜§2 と同じ手順と設定で測り直した。違いは次の 3 点。worktree は `D:/APP/GitStation-wt-mload2`、DB は `forge_mload2`、TAG は `dd1` / `dd2`。
前回からの変更は 3 つ: ロックを取る順をプロジェクトの行から先にした（deadlock の修正）、文書の改訂 1 本の規則を閉じる側に倒した（503 `FG-DOC-0009`）、prepare のジョブが残っている間は自動マージが doc-lint を頼み直さない。道具は `--retry-unchecked` の既定の 5 を使った。

| 項目 | 深さ 1 | 深さ 2 | 前回（深さ 1 / 2） |
|---|---|---|---|
| マージ / `verdict` / `integrity.ok` | 200/200、ok、ok | 200/200、ok、ok | 同じ |
| **捌く速さ**（`drain.per_min`） | **74.1/分**（161.2 s） | **67.5/分**（176.8 s） | 63.3 / 56.3 |
| 作成→投入 p50 / p95（s） | 105.2 / 145.0 | 107.7 / 183.9 | 125.2 / 166.4、133.7 / 189.1 |
| 投入→マージ p50 / p95（s） | 29.3 / 42.3 | 9.5 / 16.3 | 15.8 / 40.8、18.3 / 42.5 |
| MR の作成 p50 / p95（ms） | 4553 / 5783 | 2199 / 4361 | 2360 / 5983、2451 / 5787 |
| **1 件あたり `lock_wait_ms` + `land_ms`** | **213.3 ms** | **248.3 ms** | 251.6 / 272.8（目標 ≤ 15） |
| バッチ（すべて landed）| 11 個（大きさ 32 が 3） | 41 個（1 が 12） | 41 / 36 |
| `land_ms` の p50（大きさ 1 / 最大）、`git_spawns` | 1792（1 個）/ 4686 ms（32）、8 / 101 | 578 / 3730 ms（20）、8 / 65 | 529 / 5404、8 / 101 |
| `build_ms` p50 / p95 | 11114 / 22502 | 1924 / 5089 | 1442 / 9973、1523 / 12153 |
| `FG-REVIEW-0028` | 0 | 0 | 2 / 0 |
| deadlock（serve・worker のログ） | 0 | 0 | 2 + 5 / — |
| 作成の 503 `FG-DOC-0009` = 再試行 | 31 回（25 本、最大 2 回/本） | 27 回（27 本、1 回/本） | （前は規則を飛ばして作成。深さ 2 で 58 回） |
| 再試行で作れた / あきらめた | 25 / 0 | 27 / 0 | — |
| `FG-DOC-0009` の `reason` | すべて `budget`（5 s） | すべて `budget` | — |
| 自動マージの doc-lint の頼み直し（`forge.auto_merge.doc_lint_requested`） | 0 | 0 | 185 / 177 |
| `check.spec_index` のジョブ | 0 行（spec の索引は prepare の中で 1 回。`forge.spec_index.recorded` 200、同じ (MR, head) の重複 0） | 同じ | — |
| 深さ 2 のバッチ（`depth = 2`） | 0 | 0 | 0 / 0（§5 M3 のまま） |
| 消えた MR / 順の入れ替わり | 0 / 0 | 0 / 0 | 0 / 0 |

順は §3 と同じ方法で数えた。DB での結果: 着地したバッチの終わりの順の逆転は 0。古いエントリーが新しいエントリーより後のバッチに入ったものも 0。前のバッチが終わる前に作られたバッチも 0。エントリーと MR は 400 件すべて `merged`。`main` に無い改訂は 0、衝突の印も 0。

### いまの詰まり: worker のジョブの枠（4）

作成から投入までの時間のほとんどは、**prepare のジョブが始まるまでの待ち**。着地の待ちではない。

- 作成→prepare の開始の p50 / p95 は、深さ 1 で 98.0 / 127.7 s、深さ 2 で 54.0 / 103.0 s。prepare 1 回にかかる時間は p50 1.7 s、p95 4.7 / 2.6 s。始まった後はすぐ終わる。
- worker の枠は `forge.worker.jobs` の `job_slots=4`（`review.worker_job_concurrency` の既定）。深さ 1 では prepare の仕事の合計が 482 s で、それが 158 s の間に収まっている。並ぶ数は平均 3.05 で、200 本 ÷ 158 s ≈ 76/分 は捌く速さの 74/分と同じ。深さ 2 でも 381 s ÷ 124 s で平均 3.07 だった。
- 残りの枠は、`main` が動くたびの mergeability の確かめ直しが使う。数は 716 回と 832 回、`forge.review.mergeability_deferred` が 86 回と 107 回（「1 回の push で見られる数を超えた」）。深さ 2 は着地が 41 回と多い。そのぶん確かめ直しも増え、prepare から投入までが p50 29.6 s、p95 148.3 s に延びた。
- 2 番目の詰まりは着地の区間で、§5 M2 と変わらない（1 件あたり約 3 回の git の起動、213 / 248 ms）。深さ 1 で列車が大きくなった（11 個）ので、`build_ms` の p50 も 11 s に延びている。

**次の手の候補**（直していない）: 二つある。一つは worker の枠を増やすか、prepare に専用の枠を割り当てること。もう一つは、着地のたびに開いている MR すべての mergeability を確かめ直すのをやめ、まとめるか間引くこと。そのうえで着地の区間から git の起動を除く（S10）。

片づけ: serve と worker は記録した PID だけを止めた。`D:/APP/gs-mload2-env` と `D:/APP/gs-target-mload2` は消した。前回の DB `forge_mload` は DROP した。今回の `forge_mload2` は開発のクラスターに残している。
結果のファイル（JSON・JSONL・serve と worker のログの gz）はリポジトリに入れていない。作業のスクラッチにだけ置いてある。

## 8. 再測定: worker のレーンの後（`main` 4692756d、5fc00609 を含む、2026-11-28 夜）

§7 と同じ手順で測り直した（worktree `D:/APP/GitStation-wt-mload3`、DB `forge_mload3`、TAG `ld1` / `ld2` / `lc0` / `lp3`。4 回とも同じ DB で、1 回ごとに新しいプロジェクト）。
前回からの変更は 2 つ。prepare 専用の枠 `review.worker_prepare_slots`（既定 1）と、確かめ直しをまとめる窓 `review.mergeability_coalesce_ms`（既定 1000）。
`forge.review.mergeability_coalesced` は debug なので、serve と worker を `RUST_LOG=info,forge_db=debug` で起動した。製品のコードと道具は変えていない。

**レーンの設定**: `database.write_max_connections` は既定の 10 のまま（半分は 5）。worker の起動ログは `forge.worker.jobs job_slots=4 prepare_slots=1` で、`forge.worker.prepare_lane_off` は出ていない（レーンは on）。`lp3` だけは `write_max_connections = 14`・`worker_prepare_slots = 3` にした（`job_slots=4 prepare_slots=3`）。

| 項目 | 深さ 1（`ld1`） | 深さ 2（`ld2`） | 深さ 1・窓 0（`lc0`） | 参考: 深さ 1・prepare 3 枠（`lp3`） | §7（深さ 1 / 2） |
|---|---|---|---|---|---|
| マージ / `verdict` / `integrity.ok` | 200/200、ok、ok | 200/200、ok、ok | 200/200、ok、ok | 200/200、ok、ok | 同じ |
| **捌く速さ**（`drain.per_min`） | **108.3/分**（110.2 s） | **101.7/分**（117.4 s） | 91.5/分（130.5 s） | 73.3/分（162.8 s） | 74.1 / 67.5 |
| 作成→投入 p50 / p95（s） | 48.9 / 106.9 | 48.6 / 105.9 | 64.5 / 135.6 | 61.9 / 146.4 | 105.2 / 145.0、107.7 / 183.9 |
| **作成→prepare の開始 p50 / p95（s）** | **31.5 / 58.0** | **35.7 / 65.1** | 41.0 / 72.9 | 46.7 / 90.3 | 98.0 / 127.7、54.0 / 103.0 |
| prepare 1 回 p50 / p95（ms） | 1390 / 1890 | 1557 / 2047 | 1786 / 2496 | 3647 / 4455 | p50 1.7 s |
| prepare の後→投入 p50 / p95（s） | 0.7 / 88.2 | 0.7 / 71.1 | 0.9 / 115.7 | 1.8 / 91.2 | 29.6 / 148.3（深さ 2） |
| 投入→マージ p50 / p95（s） | 14.7 / 23.4 | 17.3 / 32.1 | 17.7 / 23.3 | 64.1 / 80.7 | 29.3 / 42.3、9.5 / 16.3 |
| MR の作成 p50 / p95（ms） | 1848 / 2395 | 2029 / 2521 | 2857 / 3342 | 3824 / 5169 | 4553 / 5783、2199 / 4361 |
| **1 件あたり `lock_wait_ms` + `land_ms`** | **155.3 ms** | **161.5 ms** | 182.8 ms | 225.5 ms | 213.3 / 248.3（目標 ≤ 15） |
| バッチ（すべて landed）、最大の大きさ | 16 個、31 | 14 個、32 | 17 個、30 | 8 個、32（5 個） | 11 / 41 |
| `git_spawns`（大きさ 1 / 最大） | 8 / 98 | 8 / 101 | 8 / 95 | 8 / 101 | 8 / 101、8 / 65 |
| **mergeability の確かめ直し**（`mergeability_checked`） | **478** | **469** | 556 | 589 | 716 / 832 |
| **まとめた数**（`mergeability_coalesced`） | **4066** | **2732** | 0（窓 0） | 5551 | — |
| `mergeability_deferred`（上限 50 を超えた回） | 72 | 60 | 62 | 93 | 86 / 107 |
| 作成の 503 `FG-DOC-0009` | **0** | **0** | 0 | 47 回（29 本、すべて作れた） | 31 / 27 |
| `FG-REVIEW-0028` / deadlock | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 |
| 深さ 2 のバッチ（`depth = 2`） | 0 | 0 | 0 | 0 | 0 / 0（§5 M3 のまま） |
| 消えた MR / 順の入れ替わり | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 |

順は §3 と同じ SQL で数えた。4 回を通して、バッチの終わりの逆転 0、エントリーの逆転 0、重なったバッチ 0。エントリーと MR は 800 件すべて `merged`。ERROR の行・panic は 0。

**窓の効き目**（深さ 1、1000 ms と 0 の比較）: 確かめ直しは 556 → 478 回（−14 %）、捌く速さは 91.5 → 108.3/分、prepare の後→投入の p95 は 115.7 → 88.2 s。窓は効いている（どちらも 1 回だけの測定）。

### いまの詰まり

1. **mergeability の扇の上限が、古い MR を後回しにする**（最大の詰まり）。prepare の後→投入は p50 0.7 s、p95 88 s で、遅いのは最初に作った MR に集中している（深さ 1 では MR 9〜12 が 102 s）。
   着地のたびに確かめ直す MR は `ORDER BY updated_at DESC` で 50 件まで（`review.mergeability_fanout_max`、`crates/forge-db/src/review/refresh.rs`）。それより古い MR は `unchecked` のまま残る。MR 9 は 14:44:55 に prepare を終えた。次の確かめ直しは、最後の `mergeability_deferred`（14:46:20、deferred 28）の後、開いている MR が 50 を切った 14:46:37 だった。それまでは 30 s ごとの sweep（`moved=20`）でも確かめ直されていない。
2. **prepare は枠を増やしても速くならない**。worker の 5 枠の平均の使用は 3.9〜4.0、5 枠すべてが埋まっているのは時間の約半分。prepare の仕事の合計は 288 s。
   `lp3`（枠 3）では、prepare 1 回が 1.39 → 3.65 s、確かめ直し 1 回が 0.7 → 1.9 s と 2 倍以上に延びた。作成も遅くなり、`FG-DOC-0009 reason=budget` が 47 回出た。仕事が並ぶほど、git の起動とディスクを取り合って 1 回ずつが遅くなる。枠は既定の 1 のままがよい。
3. 着地の区間は 1 件あたり 155〜162 ms、約 3 回の git の起動（§5 M2 のまま、S10 の目標 ≤ 15 ms には遠い）。

**次の手**（直していない）:
- 扇の選び方を「自動マージが掛かっていて prepare の済んだ MR を、古い順に先に」にする。または、そうした MR は上限の外にする。先頭の MR が待たされなくなる。
- そのうえで prepare の中の git の仕事を減らす（`checks_ms` p50 0.7 s）。そのあと着地の区間から git の起動を除く（S10）。

片づけ: serve と worker は記録した PID だけを止めた。`D:/APP/gs-mload3-env` と `D:/APP/gs-target-mload3` は消した。前回の DB `forge_mload2` は DROP した。今回の `forge_mload3` は開発のクラスターに残している。
結果（JSON・JSONL・設定・serve と worker のログの gz）はリポジトリに入れていない。作業のスクラッチ `mload3-results` にだけ置いてある。

## 9. 再測定: 確かめ直しの「自動マージ待ちを先に」の後（`main` b1f78730、f74ad69b を含む、2026-11-28 深夜）

§8 と同じ手順と設定で測り直した。worktree `D:/APP/GitStation-wt-mload4`、DB `forge_mload4`、TAG `ad1` / `ad2`（同じ DB で 1 回ごとに新しいプロジェクト）。
prepare のレーンは on（`job_slots=4 prepare_slots=1`）、窓は 1000 ms、`RUST_LOG=info,forge_db=debug`。製品のコードと道具は変えていない。
前回からの変更は 1 つ。着地の後の確かめ直しの扇（上限 `review.mergeability_fanout_max` 50）が、自動マージが mergeability を待っている MR を古い順に先に選ぶ（ADR-0037 Amendment 2026-11-28）。

| 項目 | 深さ 1（`ad1`） | 深さ 2（`ad2`） | §8（`ld1` / `ld2`） |
|---|---|---|---|
| マージ / `verdict` / `integrity.ok` | 200/200、ok、ok | 200/200、ok、ok | 同じ |
| **捌く速さ**（`drain.per_min`） | **103.8/分**（115.0 s） | **103.5/分**（115.4 s） | 108.3 / 101.7 |
| 作成→投入 p50 / p95（s） | 57.2 / 84.6 | 56.8 / 87.8 | 48.9 / 106.9、48.6 / 105.9 |
| 作成→prepare の開始 p50 / p95（s） | 34.5 / 65.3 | 37.3 / 68.5 | 31.5 / 58.0、35.7 / 65.1 |
| prepare 1 回 p50 / p95（ms） | 1565 / 2010 | 1627 / 2194 | 1390 / 1890、1557 / 2047 |
| **prepare の後→投入 p50 / p95（s）** | **1.0 / 45.0** | **0.9 / 55.1** | 0.7 / 88.2、0.7 / 71.1 |
| 投入→マージ p50 / p95（s） | 23.7 / 37.5 | 21.2 / 34.5 | 14.7 / 23.4、17.3 / 32.1 |
| MR の作成 p50 / p95（ms） | 1907 / 2513 | 2289 / 2888 | 1848 / 2395、2029 / 2521 |
| **1 件あたり `lock_wait_ms` + `land_ms`** | **170.2 ms** | **166.4 ms** | 155.3 / 161.5（目標 ≤ 15） |
| バッチ（すべて landed）、最大の大きさ | 12 個、32（2 個） | 12 個、32（2 個） | 16 / 14 |
| `git_spawns`（着地、大きさ 1 / 32） | 8 / 101 | 8 / 101 | 8 / 98、8 / 101 |
| `build_ms` p50 / p95 | 4859 / 11706 | 6542 / 10544 | — |
| 確かめ直し（`mergeability_checked`）、うち `superseded` | 518、59 | 491、32 | 478 / 469 |
| まとめた数（`mergeability_coalesced`） | 4725 | 2960 | 4066 / 2732 |
| **`mergeability_deferred`** の回数 | 89 | 50 | 72 / 60 |
| **その `armed`**（合計 / p50 / 最大、50 枠すべてが armed の回） | **2122 / 32 / 50、2 回** | **1403 / 24 / 50、10 回** | （項目なし） |
| 作成の 503 `FG-DOC-0009` / `FG-REVIEW-0028` / deadlock | 0 / 0 / 0 | 0 / 0 / 0 | 0 / 0 / 0 |
| 深さ 2 のバッチ（`depth = 2`） | 0 | 0 | 0（§5 M3 のまま） |
| 消えた MR / 順の入れ替わり / ERROR・panic | 0 / 0 / 0 | 0 / 0 / 0 | 0 / 0 / 0 |

順は §3 と同じ SQL で数えた。2 回でバッチの終わりの逆転 0、エントリーの逆転 0、重なったバッチ 0、エントリーと MR は 400 件すべて `merged`。

**効き目**: prepare の後→投入の p95 は 88 → 45 s（深さ 1）、71 → 55 s（深さ 2）と縮んだ。`armed` は扇の半分ほど（p50 24〜32）を占め、自動マージを待つ MR は選ばれている。
ただし捌く速さは変わらない（103〜104/分、§8 と揺れの範囲）。いちばん遅いのは今回も最初のころの MR で、MR 9・10 が 84 s、2 回目の iid 9〜13 が 84〜91 s 待った。

### いまの詰まり: worker の取り出しの順（確かめ直しが prepare の後ろに並ぶ）

1. **扇に選ばれても、確かめ直しのジョブがすぐには走らない**（最大の詰まり）。`forge.jobs.succeeded` の `ready_to_claim_ms` を見ると、自動マージを待つ MR（prepare 済み、まだ投入されていない）の確かめ直しは、取り出されるまで p50 27.1 s、p95 35.7 s（深さ 2 では 26.8 / 49.1 s）待っている。ほかの確かめ直しは p50 3.9 s。
   原因は取り出しの優先度（`crates/forge-db/src/jobs/queue.rs` `priority_sql`）。prepare は 1 段、確かめ直しは 3 段で、1 段に上がるのはキューのエントリーがあるときだけ。投入の前の確かめ直しは、自動マージ待ちでも 3 段のままになる。prepare が 200 本並んでいる間は一般の枠の後ろに回り、5 枠の平均の使用は 4.3〜4.7 になる。
   例: MR 10 は 16:48:26 に prepare を終え、24.5 s 後に扇で選ばれた。ジョブが走ったのは 48 s 後で、そのときも結果は `superseded` になり、投入は 84.6 s 後だった。
2. **prepare 自体の待ち**: 作成→prepare の開始は p50 35〜37 s。これが作成→投入（p50 57 s）の大部分を占める。prepare の仕事の合計は 322〜342 s で、最後の prepare は作成の開始から 80〜87 s 後に終わる。
3. **後半はキューの組み立てと着地が直列になる**: 60 s 以降、バッチは組み立て（大きさ 32 で 8〜12 s、`git_spawns` 240 前後）と着地（3.5〜5 s）を切れ目なく繰り返す。最後の投入から最後のマージまでは 30〜34 s。深さ 2 でも組み立てと着地は重ならない（§5 M3）。
4. 小さなこと: 1 回の着地で、着地した MR の数だけ扇が回る（大きさ 7 のバッチなら 0.1 s おきに 7 回、`check_seq` が 7 進む）。`coalesced` が 3000〜4700、`superseded` が 32〜59 になるのはこのため。

**次の手**（直していない）:
- 取り出しの優先度で、「自動マージが mergeability を待っている（armed）」MR の確かめ直しを、キューのエントリーがあるときと同じ 1 段に上げる（`priority_sql` の 1 行の条件を足す）。扇の選び方と同じ条件を使う。prepare の後→投入の p95（45〜55 s）が数秒まで縮むはず。
- そのあと、1 回の着地につき扇を 1 回にまとめる。さらに prepare の git の仕事（`checks_ms` p50 0.8 s）と、組み立て・着地の git の起動を減らす（S10、文書のキューで深さ 2 を効かせる）。

片づけ: serve と worker は記録した PID だけを止めた。`D:/APP/gs-mload4-env` と `D:/APP/gs-target-mload4` は消した。前回の DB `forge_mload3` は DROP した。今回の `forge_mload4` は開発のクラスターに残している。
結果（JSON・JSONL・設定・serve と worker のログの gz）はリポジトリに入れていない。作業のスクラッチ `mload4-results` にだけ置いてある。

## 10. 再測定: 確かめ直しの段の後（`main` d20e480f、d5e4532d を含む、2026-11-29）

§9 と同じ手順と設定で測り直した。worktree `D:/APP/GitStation-wt-mload5`、新しい DB `forge_mload5`、TAG `pr1` / `pr2`（同じ DB で 1 回ごとに新しいプロジェクト）。
レーン on（`job_slots=4 prepare_slots=1`）、窓 1000 ms、`RUST_LOG=info,forge_db=debug`。製品のコードと道具は変えていない。
前回からの変更は 2 つ（ADR-0037 Amendment 2026-11-29）。自動マージが待つ MR の確かめ直しを取り出しの 1 段にした（prepare・refresh は 2 段、300 s 待てば 1 段）。扇は 1 回の着地の push につき 1 回（後の着地が先へ進めた tip の event は `mergeability_fanout_continued` で何も頼まない）。

| 項目 | 深さ 1（`pr1`） | 深さ 2（`pr2`） | §9（`ad1` / `ad2`） |
|---|---|---|---|
| マージ / `verdict` / `integrity.ok` | 200/200、ok、ok | 200/200、ok、ok | 同じ |
| **捌く速さ**（`drain.per_min`） | **95.5/分**（125.0 s） | **99.4/分**（120.1 s） | 103.8 / 103.5 |
| 作成→投入 p50 / p95（s） | 48.7 / 93.7 | 51.9 / 96.8 | 57.2 / 84.6、56.8 / 87.8 |
| **作成→prepare の開始 p50 / p95（s）** | **43.0 / 85.5** | **45.6 / 89.7** | 34.5 / 65.3、37.3 / 68.5 |
| prepare 1 回 p50 / p95（ms） | 1758 / 2205 | 1833 / 2475 | 1565 / 2010、1627 / 2194 |
| prepare の後→投入 p50 / p95（s） | 0.7 / 26.0 | 0.8 / 21.6 | 1.0 / 45.0、0.9 / 55.1 |
| 投入→マージ p50 / p95（s） | 35.4 / 53.6 | 31.2 / 45.1 | 23.7 / 37.5、21.2 / 34.5 |
| MR の作成 p50 / p95（ms） | 2451 / 2981 | 2695 / 3475 | 1907 / 2513、2289 / 2888 |
| **1 件あたり `lock_wait_ms` + `land_ms`** | **187.5 ms** | **171.1 ms** | 170.2 / 166.4（目標 ≤ 15） |
| バッチ（すべて landed）、大きさ 32 の数 | 10 個、4 | 10 個、3 | 12 / 12 |
| `git_spawns` 着地（1 / 32）、組み立て（32） | 8 / 101、229〜261 | 8 / 101、209〜261 | 8 / 101、240 前後 |
| `build_ms` p50 / p95、`land_ms`（大きさ 32 の p50） | 6809 / 13979、6397 | 8260 / 13715、6082 | 4859 / 11706、6542 / 10544 |
| **自動マージ待ちの確かめ直しの `ready_to_claim_ms` p50 / p95** | **1.4 / 5.7 s**（42 回） | **1.8 / 6.2 s**（31 回） | 27.1 / 35.7 s、26.8 / 49.1 s |
| ほかの確かめ直しの同 p50 / p95 | 3.8 / 17.6 s | 3.0 / 6.5 s | p50 3.9 s |
| prepare の `ready_to_claim_ms` p50 / p95 / 最大、300 s 超 | 43.0 / 85.6 / 93.8 s、0 | 45.6 / 89.7 / 93.3 s、0 | — |
| **扇（頼むもの）の回数 / 着地の回数** | **4 / 10**（`continued` 196） | **1 / 10**（`continued` 199） | 200 / 12（着地した MR ごと） |
| 確かめ直し（`checked`）、うち `superseded` | 577、6 | 380、3 | 518、59 / 491、32 |
| `coalesced` / `deferred`（その `armed`） | 22 / 2（0） | 0 / 0 | 4725 / 89、2960 / 50 |
| 作成の 503・`FG-REVIEW-0028`・deadlock・ERROR・panic | すべて 0 | すべて 0 | すべて 0 |
| 深さ 2 のバッチ（`depth = 2`） | 0 | 0 | 0（§5 M3 のまま） |
| 消えた MR / 順の入れ替わり | 0 / 0 | 0 / 0 | 0 / 0 |

順は §3 と同じ SQL（2 回でバッチの終わりの逆転 0、エントリーの逆転 0、重なったバッチ 0、エントリーと MR は 400 件すべて `merged`）。

**効き目**: 自動マージ待ちの確かめ直しの取り出しの待ちは 27 s → 1.4〜1.8 s（p95 6 s）。prepare の後→投入の p95 は 45〜55 → 22〜26 s。扇は 200 回 → 1〜4 回になり、`deferred` はほぼ 0、`superseded` は 59 → 3〜6。
**prepare の飢えは無い**（300 s を超えて待った prepare 0、最大 94 s）。ただし作成→prepare の開始は p50 +9 s、p95 +20 s と延び、最後の prepare の終わりは 80〜87 → 108〜111 s。prepare 1 回も 1.6 → 1.8 s。worker の 5 枠の平均の使用は 4.6〜5.0（5 枠すべてが埋まるのは 56〜68 %）、prepare の仕事の合計は 361〜382 s。
捌く速さは 95〜99/分で §9（104/分）から上がっていない（1 回ずつの測定で、揺れの範囲を少し下回る）。

### いまの詰まり: 文書のキューの組み立てと着地が直列（約 23 s で 32 件）

1. **最大の詰まりはキューの中**。投入→マージは p50 31〜35 s と §9（21〜24 s）より延びた。60 s 以降は、バッチ n の着地の時刻にバッチ n+1 の組み立てが始まる（深さ 1: 着地 5 が 49.5 s、組み立て 6 の開始 49.5 s。深さ 2: 着地 15 が 63.1 s、組み立て 16 の開始 63.2 s）。
   1 周は組み立て 12.4〜14.0 s（大きさ 32、`git_spawns` 229〜261、1 件 ≈ 7〜8 回）+ 着地 6.1〜6.8 s（`git_spawns` 101）≈ 21〜23 s。上限は約 85〜90/分で、捌く速さ 95〜99/分（前半の小さな列車を含む）と合う。最後の投入から最後のマージまでは 10〜29 s。
   深さ 2 でも組み立てと着地は重ならない（`depth = 2` のバッチ 0、§5 M3）。
2. prepare の段（作成→prepare の開始 p50 43〜46 s）は 2 番目。worker の 5 枠を `merge_request.conflict_scan`（取り出しの待ち p50 12〜34 s）・確かめ直し・`search.index_documents`・`ci.pipeline_create` と分け合う。prepare は 200 本を約 108 s（≈ 111/分）で終えるので、いまはキュー（≈ 85〜90/分）より速い。
3. 観察: merge_pushed の subscriber は着地の event を 5〜25 s 遅れて処理する（深さ 2: 83.3 s の着地を 108.5 s に処理）。そのため途中の着地の event はほぼすべて `continued` になり、頼む扇は最後に追いついたときだけ走る（4 / 1 回）。マージは止まらず結果は正しい。着地の直後の確かめ直しが遅れて来ることには注意。

**次の手**（直していない）:
- 文書のキューで、着地の間に次のバッチを組み立てる（計画 18 §S9・§S10 の深さ 2 の「組み立てを着地と並べる」）。1 周が約 23 s から約 14 s（組み立ての時間）になり、上限は ≈ 135/分 に上がる見込み。
- そのうえで組み立ての git の起動を減らす（大きさ 32 で 229〜261 回）、そのあと着地の区間の git の起動（101 回、1 件あたり 171〜188 ms、S10 の目標 ≤ 15 ms）を除く。

片づけ: serve と worker は記録した PID だけを止めた。`D:/APP/gs-mload5-env` と `D:/APP/gs-target-mload5` は消した。前回の DB `forge_mload4` は DROP した。今回の `forge_mload5` は開発のクラスターに残している。
結果（JSON・JSONL・設定・serve と worker のログの gz）はリポジトリに入れていない。作業のスクラッチ `mload5-results` にだけ置いてある。

## 11. 再測定: 文書のキューの組み立てを着地と重ねた後（`main` 3edd3faf、6e3b9774・02de338d を含む、2026-11-29）

§10 と同じ手順と設定で測り直した。worktree `D:/APP/GitStation-wt-mload6`、新しい DB `forge_mload6`、TAG `ov1` / `ov2`（同じ DB で 1 回ごとに新しいプロジェクト）。
レーン on（`job_slots=4 prepare_slots=1`）、窓 1000 ms、`RUST_LOG=info,forge_db=debug`。製品のコードと道具は変えていない。
前回からの変更は 1 つ（ADR-0037 Amendment 2026-11-29 b）。深さ 2 では、文書のキューが先頭のバッチを着地させている間に、その列車の上に次のバッチを組み立てる。
重なりは `batch_built` のログの `depth` / `parent_batch_id` で数えた（表の `depth` の列は、先頭が着地した後に書かれたバッチが先頭になるので 0 のまま）。

| 項目 | 深さ 1（`ov1`） | 深さ 2（`ov2`） | §10（`pr1` / `pr2`） |
|---|---|---|---|
| マージ / `verdict` / `integrity.ok` | 200/200、ok、ok | 200/200、ok、ok | 同じ |
| **捌く速さ**（`drain.per_min`） | **89.0/分**（134.2 s） | **89.0/分**（134.1 s） | 95.5 / 99.4 |
| 作成→投入 p50 / p95（s） | 63.1 / 106.2 | 75.5 / 118.2 | 48.7 / 93.7、51.9 / 96.8 |
| 作成→prepare の開始 p50 / p95（s） | 53.7 / 99.4 | 52.9 / 110.0 | 43.0 / 85.5、45.6 / 89.7 |
| prepare 1 回 p50 / p95（ms）、最後の prepare の終わり | 1759 / 5218、126.5 s | 1870 / 4409、137.4 s | 1758 / 2205、1833 / 2475 |
| prepare の後→投入 p50 / p95（s） | 0.8 / 10.6 | 3.4 / 55.9 | 0.7 / 26.0、0.8 / 21.6 |
| **投入→マージ p50 / p95（s）** | 37.4 / 53.3 | **15.2 / 29.8** | 35.4 / 53.6、31.2 / 45.1 |
| MR の作成 p50 / p95（ms） | 2591 / 3231 | 2847 / 4708 | 2451 / 2981、2695 / 3475 |
| 作成の 503 `FG-DOC-0009 reason=budget`（再試行ですべて作れた） | 25 | 24 | 0 / 0 |
| **1 件あたり `lock_wait_ms` + `land_ms`** | **154.2 ms** | **281.5 ms** | 187.5 / 171.1（目標 ≤ 15） |
| `lock_wait_ms` p50 / 最大 | 3 / 5 | 2 / 7 | — |
| バッチ（すべて landed）、大きさ 32 の数、大きさ 1 の数 | 9 個、4、1 | **35 個**、1、9（大きさの p50 ≈ 3） | 10 / 10 |
| `git_spawns` 着地（1 / 32）、組み立て（32） | 8 / 101、229〜261 | 8 / 100、260 | 8 / 101、209〜261 |
| `build_ms` p50 / p95 | 10652 / 19985 | 2070 / 11412 | 6809 / 13979、8260 / 13715 |
| **重なった組み立て**（`batch_built` の `depth=2`、`parent_batch_id` あり） | 0 / 9 | **28 / 35**（28 個とも親の着地の区間と時間が重なる。重なり p50 0.95 s） | 0 |
| **1 周（着地から次の着地まで）** p50 / p95 | 16.2 / 29.3 s（大きさ 24 以上: p50 17.5 s = 組み立て 10.6〜20.0 s + 着地 3.5〜5.1 s） | **2.8 / 14.9 s** | 約 21〜23 s（大きさ 32） |
| 捨てた投機のバッチ（`predecessor_failed`）・`batch_abandoned`・`batch_failed` | 0 | **0** | — |
| WARN `train_ref_kept` / `train_ref_unread`（`moved_on`・`retry` も） | 0 / 0 | **0 / 0** | — |
| `merge_queue_overlap_build` の失敗 | 0 | 0 | — |
| 書き込みのプールの飽和 | 見えない（下を参照） | 同じ | — |
| 確かめ直し（`checked`）/ `coalesced` / `deferred` | 560 / 89 / 4 | 471 / 1 / 1 | 577 / 22 / 2、380 / 0 / 0 |
| `FG-REVIEW-0028`・deadlock・ERROR・panic | すべて 0 | すべて 0 | すべて 0 |
| 消えた MR / 順の入れ替わり / 違う土台への着地 | **0 / 0 / 0** | **0 / 0 / 0** | 0 / 0 |

**正しさ**（SQL、`forge_mload6`）: 2 回でバッチの終わりの逆転 0、エントリーの逆転 0、エントリーと MR は 400 件すべて `merged`、`merged` のエントリーで着地していないバッチに属するもの 0。
土台は、着地したバッチを終わりの時刻の順（id の順でも同じ）に並べ、各バッチの `base_sha` が一つ前の着地の `train_sha` と等しいかで確かめた: 食い違い 0（44 バッチ）。各プロジェクトの最後の `train_sha` は `integrity` の `main_sha`（`aa7379ad`・`cdc4236e`）と一致。
§3 の「前のバッチが終わる前に作られたバッチ」は深さ 2 で 20（重なりなので想定どおり、欠陥ではない）。

**書き込みのプール**: プールの使用はログに出ない（`forge.db.*` に待ちの記録なし）。`acquire_timeout` は 0 行。`pg_stat_activity`（application_name `forge`、1 秒ごと）では接続 37〜39 本（開いたまま）、`active` 平均 0.2〜0.3・最大 4〜5、`Lock` 待ち最大 2〜3。DB は詰まりではない。

**効き目**: 重なりは効いている。深さ 2 で投入→マージは p50 37 → 15 s、1 周は 17.5 s → 2.8 s（p50）。捨てた投機 0、train ref の WARN 0。
ただし**捌く速さは 89/分のまま（深さ 1 と同じ）**。キューが速くなったぶん、列車が小さくなった（35 個、大きさの p50 ≈ 3）。1 件あたりの着地は 154 → 282 ms と悪くなった（バッチごとの固定の仕事 ≈ 8 回の git の起動・0.5〜1 s が件数で割れない）。
2 回とも §10（95〜99/分）を少し下回り、作成の 503 `FG-DOC-0009 reason=budget` が 0 → 24〜25 回に戻った。同じ機械で他の仕事と並んだ揺れと見る（1 回ずつの測定）。

### いまの詰まり: prepare（worker の枠）。キューではない

1. **捌く速さを決めているのは prepare の終わり**。最初の作成から数えて、最後の prepare の終わり 126.5 / 137.4 s に対し、最後のマージは 156.3 / 158.7 s（差 21〜30 s は最後の数本の投入と着地）。prepare の後→投入は p50 0.8〜3.4 s、投入→マージは深さ 2 で p50 15 s なので、prepare が終わればすぐ流れる。
   作成→prepare の開始は p50 53〜54 s（§10 から +10 s）。`merge_request.prepare` の `ready_to_claim_ms` p50 48〜54 s、p95 99〜110 s。prepare の仕事の合計 ≈ 200 × 1.8 s = 360 s を、5 枠を `merge_request.conflict_scan`（取り出しの待ち p50 22〜37 s）・確かめ直し・`search.index_documents`・`check.spec_drift`・`ci.pipeline_create` と分け合って ≈ 130 s で終える（≈ 90/分）。5 枠の平均の使用 4.8〜5.5、5 枠すべてが埋まるのは 69〜77 %。
2. 深さ 2 ではキューが入ってくる速さに追いつくので、列車が小さく、着地の 1 件あたりが重い（S10 の目標 ≤ 15 ms からは 19 倍）。いまは速さを決めていない。
3. 大きさ 32 の組み立ての `git_spawns` 229〜261 回、着地 100〜101 回は §10 から変わらない。

**次の手**（直していない）:
- prepare の段を速くする。§8 で枠を増やすと git とディスクの取り合いで 1 回ずつが遅くなったので、枠ではなく仕事を減らす: prepare の git の仕事（`checks_ms` p50 0.9〜1.0 s）と、自動マージ待ちの文書の MR に対する `conflict_scan`・`spec_drift`・`index_documents` を prepare の後ろに回す（取り出しの優先度を下げる）か、prepare と一つにまとめる。
- その後でキューが詰まりに戻ったら、組み立て（大きさ 32 で 260 回）と着地（101 回）の git の起動を減らす（S10）。深さ 2 の小さな列車の 1 件あたりの重さも、この固定の仕事を減らせば下がる。

片づけ: serve と worker は記録した PID だけを止めた。`D:/APP/gs-mload6-env` と `D:/APP/gs-target-mload6` は消した。前回の DB `forge_mload5` は DROP した。今回の `forge_mload6` は開発のクラスターに残している。
結果（JSON・JSONL・設定・`pg_stat_activity` の記録・serve と worker のログの gz）はリポジトリに入れていない。作業のスクラッチ `mload6-results` にだけ置いてある。

## 12. 再測定: prepare の git の仕事を減らした後（`main` 2d26d173、fcd18322・1174c1e1 を含む、2026-11-29）

**1 日の進み**（`drain.per_min`、1 回ずつの測定）:

| | §0 | §7 | §8 | §9 | §10 | §11 | §12 |
|---|---|---|---|---|---|---|---|
| 主な変更 | S9・S10 | 重複の除去 | worker のレーン | 自動マージ待ちを先に | 確かめ直しの段 | 組み立てと着地の重なり | merge-base を覚える・版の無い MR を扇から外す |
| 深さ 1（/分） | 63.3 | 74.1 | 108.3 | 103.8 | 95.5 | 89.0 | 82.0 |
| 深さ 2（/分） | 56.3 | 67.5 | 101.7 | 103.5 | 99.4 | 89.0 | 88.1 |

§11 と同じ手順と設定で測り直した。worktree `D:/APP/GitStation-wt-mload7`、新しい DB `forge_mload7`、TAG `jc1` / `jc2`（同じ DB で 1 回ごとに新しいプロジェクト）。
レーン on（`job_slots=4 prepare_slots=1`）、窓 1000 ms。製品のコードと道具は変えていない。§11 との違いは 1 つだけ: git の起動を数えるため、**worker だけ** `RUST_LOG=info,forge_db=debug,forge_git=debug,forge_checks=debug`（`forge.git.spawn`・`forge.git.merge_base_remembered`・`forge.spec_index.base_kept` を出す）。
前回からの変更は 2 つ（ADR-0037 追記 2026-11-29 c、1174c1e1）。merge base を (tip, head) ごとに 1 回だけ git に聞き、merge base の spec の索引を取っておく。扇・確かめ直しの先延ばし・sweep が版の無い MR を選ばない。

| 項目 | 深さ 1（`jc1`） | 深さ 2（`jc2`） | §11（`ov1` / `ov2`） |
|---|---|---|---|
| マージ / `verdict` / `integrity.ok` | 200/200、ok、ok | 200/200、ok、ok | 同じ |
| **捌く速さ**（`drain.per_min`） | **82.0/分**（145.6 s） | **88.1/分**（133.5 s） | 89.0 / 89.0 |
| 作成→投入 p50 / p95（s） | 60.2 / 102.2 | 66.3 / 109.2 | 63.1 / 106.2、75.5 / 118.2 |
| 作成→prepare の開始 p50 / p95（s） | 51.0 / 96.9 | 55.4 / 92.1 | 53.7 / 99.4、52.9 / 110.0 |
| **prepare 1 回 p50** / p95（ms）、最後の prepare の終わり | **1738** / 4101、123.7 s | **1804** / 4898、126.4 s | 1759 / 5218、126.5 s；1870 / 4409、137.4 s |
| **prepare の取り出しの待ち p50** / p95（s） | **51.0** / 96.9 | **55.4** / 90.0 | 48〜54 / 99〜110 |
| **prepare 1 回の git の起動**（推定、下を参照） | **≈ 22** | **≈ 24** | （実 git のテストで 32） |
| worker の git の起動の合計（MR あたり）、うち `merge-base` | 9511（47.6）、706 | 7936（39.7）、705 | — |
| 覚えた merge base を使った回数 / 取っておいた索引を使った回数 | 775 / 197 | 527 / 196 | — |
| prepare の後→投入 p50 / p95（s） | 0.8 / 28.6 | 1.3 / **55.5** | 0.8 / 10.6、3.4 / 55.9 |
| 投入→マージ p50 / p95（s） | 46.2 / 60.4 | 15.0 / 30.4 | 37.4 / 53.3、15.2 / 29.8 |
| MR の作成 p50 / p95（ms）、503 `FG-DOC-0009 reason=budget`（再試行ですべて作れた） | 2384 / 5250、10 回 | 2959 / 5055、48 回（32 本） | 2591 / 3231、25；2847 / 4708、24 |
| **1 件あたり `lock_wait_ms` + `land_ms`** | **222.5 ms** | **314.3 ms** | 154.2 / 281.5（目標 ≤ 15） |
| `lock_wait_ms` p50 / 最大 | 2 / 5 | 3 / 8 | 3 / 5、2 / 7 |
| バッチ（すべて landed）、大きさ | 9 個（32 が 4、1 が 1） | 26 個（最大 26、1 が 5） | 9 / 35 |
| `git_spawns` 着地（1 / 32）、組み立て（32） | 8 / 101、229〜238 | 7 / —（26 で 82）、26 で 212 | 8 / 101、229〜261 |
| `build_ms` p50 / p95 | 11256 / 17281 | 4084 / 16266 | 10652 / 19985、2070 / 11412 |
| 重なった組み立て（`depth=2`、親の着地と時間が重なる） | 0 / 9 | 22 / 26（重なり p50 1.9 s） | 0 / 9、28 / 35 |
| 1 周（着地から次の着地）p50 / p95（s） | 17.7 / 27.1 | 4.8 / 15.9 | 16.2 / 29.3、2.8 / 14.9 |
| **5 枠の平均の使用 / 5 枠すべてが埋まる割合** | **3.48 / 53 %** | **3.46 / 57 %** | （§11 は別の数え方で 4.8〜5.5 / 69〜77 %） |
| prepare が同時 4 本（上限）の割合 | 71 % | 75 % | — |
| 確かめ直し（`checked`）/ `coalesced` / `deferred` | 449 / 30 / 1 | 349 / 0 / 0 | 560 / 89 / 4、471 / 1 / 1 |
| **`mergeability_checked status=check_failed reason=no_version`** | **0** | **0** | 288（2 回分） |
| 版が無いので選ばなかった（debug `mergeability_no_version`） | 4 | 1 | — |
| `FG-REVIEW-0028` / deadlock / ERROR / panic | 1 / 1 / 1 / 0 | 0 / 1 / 0 / 0 | すべて 0 |
| 捨てた投機・`batch_abandoned`・`batch_failed`・train ref の WARN | 0 | 0 | 0 |
| `pg_stat_activity`: 接続 / `active` 平均・最大 / `Lock` 待ち最大 | 26〜39 / 0.28・12 / 12 | 27〜39 / 0.28・8 / 7 | 37〜39 / 0.2〜0.3・4〜5 / 2〜3 |

**数え方**: 枠の使用は `forge.jobs` の実行の区間（`run_after` + `ready_to_claim_ms` 〜 `finished_at`、`forge.jobs.succeeded` の `job_id` で結ぶ）を 0.1 s ごとに数えた。
`forge.git.spawn` は span の `request_id` をログに載せないので、prepare 1 回の起動は、1 s ごとの起動の数を種類ごとの実行の秒に最小二乗で当てはめて推定した（区切り 0.5 / 1 / 2 s で 21.7〜22.2、深さ 2 は 24.2）。
起動の内訳（worker 全体、MR あたり）は `for-each-ref` 15.1 / 11.5、`diff-tree` 9.8 / 7.3、`ls-tree` 7.3 / 7.0、`update-ref` 4.2 / 3.7、`merge-base` 3.5 / 3.5。

**正しさ**（SQL、`forge_mload7`、2 回分）: バッチの終わりの逆転 0、エントリーの逆転 0、土台の食い違い（`base_sha` ≠ 一つ前の着地の `train_sha`）0、`merged` のエントリーで着地していないバッチに属するもの 0。エントリーと MR は 400 件すべて `merged`。
各プロジェクトの最後の `train_sha` は `integrity` の `main_sha`（`f13ddfe1`・`163db503`）と一致。「前のバッチが終わる前に作られたバッチ」17 は深さ 2 の重なり（欠陥ではない）。
深さ 1 の `FG-REVIEW-0028`（ERROR、request_id `a3abd44a139c4726888a7fb341469449`）は、自動マージの `projects.update.lock` と worker の conflict_scan の `review.conflict_pair_create` の deadlock（`FG-DB-0002`、retryable）。MR 6 は後でマージされた。深さ 2 でも同じ組の deadlock が 1 回（WARN、回復）。§5 M5 とは別の組で、§7 の順の修正の外にある。

**効き目**: 起動は減った（merge base を覚えた 527〜775 回、索引を取っておいた 196〜197 回、`no_version` の空振り 288 → 0）。しかし **prepare 1 回は 1.76〜1.87 s → 1.74〜1.80 s（−1〜−4 %）、prepare の取り出しの待ちも p50 51〜55 s で変わらず**、捌く速さは 82〜88/分（§11 と揺れの範囲か少し下）。

### いまの詰まり: prepare の同時の数の上限（4）× 1 回 1.8 s

1. **捌く速さは今も prepare で決まる**。最初の作成から数えて、最後の prepare の終わりは 123.7 / 126.4 s、最後のマージは 166.7 / 162.1 s。prepare は 200 本を約 121 s（≈ 99/分）で流す。
   その間 prepare は**同時 4 本（`KIND_CAPS` の 3 + 専用の枠 1）に 71〜75 % の時間張り付いている**。一方で 5 枠全体の平均の使用は 3.5 で、5 枠すべてが埋まるのは 53〜57 % だけ。枠全体ではなく **prepare の種類の上限**が効いている。worker の実行の秒の 62〜71 % が prepare。
2. prepare 1 回は git の起動 ≈ 22〜24 回 × 1 回 ≈ 75 ms でほぼ説明できる。merge base を減らしても、残りの `for-each-ref`・`diff-tree`・`ls-tree` が大きい（MR あたり `for-each-ref` は 11〜15 回で最大）。
3. 深さ 2 だけの 2 番目: **自動マージが tip を追いかける**。prepare の後→投入が 20 s を超えた MR が 41 本（深さ 1 は 13）、最大 84 s。例: MR 230（iid 30）は 00:51:39.8 に prepare を終えて `can_be_merged`。確かめ直しの結果が出るたびに、0.3〜2.7 s 後に次の着地が tip を動かした（52:14.2 → 着地 52:14.6、52:52.2 → 52:54.8）。4 回目（53:01.7）でやっと投入。深さ 2 は約 5 s ごとに着地するので、確かめ直し（取り出しの待ち p95 25 s）が間に合わない。最後の prepare から最後のマージまでの 36 s の大部分はこれ。

**次の手**（直していない）:
- **prepare の `for-each-ref` を 1 回にまとめる**（ref の読みを prepare の初めに 1 回読み、段に渡す。ADR-0037 追記 c の既知の限界）。そのあと `diff-tree`・`ls-tree` を減らす。1 回 1.8 s → 1.2 s 前後になれば、上限 4 のままで ≈ 130/分の見込み。
- 安い実験: 5 枠目が半分の時間空いているので、prepare の `KIND_CAPS` を 3 → 4（同時 5）にして 1 回だけ測る。§8 の `lp3`（同時の数を増やすと git とディスクの取り合いで 1 回ずつが遅くなった）があるので、上の起動の削減を先にする。
- 深さ 2 の tip の追いかけ: 「確かめた tip が今の main の祖先で、変えたパスが重ならないなら投入してよい（列車の組み立てが正しさをもう一度確かめる）」を ADR で決める。

片づけ: serve と worker は記録した PID だけを止めた。§11 の pg のサンプラーが 2 つ残っていたので、測定の前に止めた（同じ作業の前回のもの）。`D:/APP/gs-mload7-env` と `D:/APP/gs-target-mload7` は消した。前回の DB `forge_mload6` は DROP した。今回の `forge_mload7` は開発のクラスターに残している。
結果（JSON・JSONL・設定・jobs の CSV・`pg_stat_activity` の記録・serve と worker のログの gz）はリポジトリに入れていない。作業のスクラッチ `mload7-results` にだけ置いてある。

## 13. A/B: §8 から §12 の下がりは揺れか（2026-11-29）

§8〜§12 の捌く速さ（深さ 1: 108.3 → 103.8 → 95.5 → 89.0 → 82.0/分）は、どれも共有の機械での 1 回ずつの測定だった。これを同じ条件で交互に測り直した。**製品のコードは変えていない**。

**条件**: detached の worktree `5fc00609`（古い）と `50a286bb`（新しい。`main` 2d26d173 + 文書）の release のビルド。負荷の道具は両方とも新しい worktree の `ops/loadtest`（`5fc00609..50a286bb` で `ops/loadtest` の差は無い）。
深さ 1、prepare のレーン on（`job_slots=4 prepare_slots=1`、全 20 回で起動ログを確かめた）、窓 1000 ms。1 回ごとに新しい DB（`forge_ab_<TAG>`）と新しい保存先。
ログは §8 と同じ `RUST_LOG=info,forge_db=debug`（§12 の `forge_git`・`forge_checks` の debug は付けない。下の `g*` の 2 回だけ `forge_git::spawn=debug`）。
注意: 同じ `CARGO_TARGET_DIR` で 2 つ目の worktree をビルドすると、cargo は相対パスで指紋を取るので**古いバイナリのまま「Finished」になる**。ソースを touch してビルドし直し、md5 と固有の文字列（`mergeability_fanout_continued`）で版を確かめた。

### 結果（`drain.per_min`、a-burst、文書 200 本）

| 版 | 回（順） | 捌く速さ（/分） | 平均 | prepare 1 回 p50（ms） | 最後の prepare の終わり（s） |
|---|---|---|---|---|---|
| 古い `5fc00609` | o1・o2・o3 | 115.7・114.2・110.4 | **113.4**（幅 5.3） | 1411〜1474 | 77・77・77 |
| 新しい `50a286bb` | n1・n2・n3（o と交互） | 89.8・74.4・95.4 | **86.5**（幅 21.0） | 1720〜2844 | 111〜165 |

古い 3 回のいちばん遅い回（110.4）が、新しい 3 回のいちばん速い回（95.4）より速い。**揺れではなく、本当に約 24 % 下がっている**。

### 二分（`main` の first-parent のマージ）

| コミット | 回 | 捌く速さ（/分） | prepare 1 回 p50（ms） |
|---|---|---|---|
| b1f78730（§9、自動マージ待ちを先に） | 1 | 113.3 | 1456 |
| d20e480f（§10、確かめ直しの段） | 6 | 128.9・114.5・132.2(g)・126.3(r)・105.1・88.1(p)、平均 115.9 | 1337〜1844 |
| **3edd3faf**（§11、組み立てと着地の重なり） | 6 | 97.1・92.4・112.2(g)・83.6(r)・79.8・86.6(p)、平均 92.0 | 1544〜2283 |
| 4582741b（§12 の前半） | 1 | 98.8（作成の 503 `FG-DOC-0009` 23 本で NOT OK、参考） | 3693 |

(g) は git の起動を数えた回、(r) は 3edd3faf を先に測った回、(p) は `pg_stat_activity` を 1 秒ごとに取った回。
d20e480f と 3edd3faf は 6 組すべてで d20e480f が速い（差 +31.8・+22.1・+20.0・+42.7・+25.3・+1.5、平均 +23.9/分。符号検定で両側 p ≈ 0.03）。順を逆にした組でも同じ。
**下がりは 3edd3faf で起きている**。b1f78730・d20e480f は古いのと同じか速い（§10 の 95.5 は揺れだった）。4582741b・2d26d173 で目立つ追加の下がりは見えない（新しいの 86.5 は 3edd3faf の 92.0 と揺れの範囲）。

### 仕組み（わかったことと、わからないこと）

3edd3faf の中で深さ 1 で変わる道は、コードを読む限り無い。`poll_front` / `overlaps` は `speculation_depth <= 1` で DB にも git にも触れずに抜け、`build` は `build_train` + 同じ段の poll で前と同じ順。worker（prepare）のコードには触れていない。測っても同じだった:
- 仕事の量は同じ: serve の event の数、worker のジョブの数（`jobs.succeeded` 1311〜1393）、バッチ 10 個の大きさの並び。
- git の起動の数も同じ（d20e480f / 3edd3faf で serve 7555 / 7389 回、worker 9385 / 9751 回、内訳もほぼ同じ）。
- 終わった後のリポジトリも同じ（ref 601 本、objects・packs も同じ、`for-each-ref` ×20 が 919 / 924 ms）。
- serve と worker の CPU 秒、`pg_active` の平均も同じ。

それでも、**同じ仕事の 1 回ずつが、最初から serve と worker の両方で遅い**。prepare 1 回は 1.34〜1.41 → 1.79〜2.19 s（最初の 50 本でもう遅い）。大きさ 32 の組み立ては 8〜12 → 12〜17 s、着地は 4〜5 → 6〜7 s。
そのため prepare の終わりが 80〜99 → 92〜135 s に延び、§11・§12 の「捌く速さは prepare で決まる」と合う。
`pg_stat_activity` を取った組では、Lock 待ちのサンプルが 3 → 14（`projects ... FOR KEY SHARE` と project の読みの tuple / transactionid）と増えた。ただしこの組は差が +1.5/分しかなく、決め手ではない。
頼まれた候補は、どれも深さ 1 の下がりの説明にならない。armed の段・300 s の aging（d20e480f）は速いほうに入っている。重なりがキューのリースを長く持つ件は、深さ 1 では重なりが走らない。

**次の手**（直していない）:
- `main` に 3edd3faf を戻したブランチ（revert）を作り、`main` と交互に 3 組測って、3edd3faf の中身が原因かを決める。
- 原因なら、3edd3faf の差分を分けて測る: `create_batch` の `FOR UPDATE` で `paused` を読むことと landed の親を読むこと、`move_train_ref` の読み直し、`train_moved_on`、`poll_front` を通すこと。その間、`pg_locks` の待ち（どのロックを誰が持つか）を取る。
- 以後の負荷試験は 1 回ずつで比べない。前の版と交互に 3 組以上測る。この機械の 1 回ずつの揺れは ±15/分ある（d20e480f の 6 回で 88〜132）。

片づけ: serve と worker は記録した PID だけを止めた（落ちた最初の試みの 2 つも PID で止めた）。detached の worktree 6 つ（`D:/APP/GitStation-wt-ab-{old,new,b1f78730,d20e480f,3edd3faf,4582741b}`）、`D:/APP/gs-target-ab`、`D:/APP/gs-ab-env` は消した。
前回の DB `forge_mload7` と今回の DB は DROP し、最後の `forge_ab_p3ed`（3edd3faf）だけを開発のクラスターに残している。結果（JSON・JSONL・設定・serve と worker のログ・`pg_stat_activity` の記録）はリポジトリに入れていない。作業のスクラッチ `ab-results` / `ab-env` にだけ置いてある。
Docker Desktop が測定の前に何度か `timed out dialing Hyper-V socket` を返したので、DB を作る手順には 5 回まで再試行を入れた（測定の途中では起きていない。全 20 回の `run-all` の rc は 0。4582741b の 1 回だけ 4）。

## 14. 3edd3faf の「下がり」は順の効果だった（2026-11-29）

§13 の「d20e480f → 3edd3faf で深さ 1 が約 24 % 下がる」を、順を入れ替えて確かめた。**製品のコードは変えていない**（直すものが無かった）。

**条件**: §13 と同じ手順（`a-burst`、深さ 1、レーン on、窓 1000 ms、`RUST_LOG=info,forge_db=debug`、1 回ごとに新しい DB と保存先、回の間は約 10 s）。版は 2 つ。
`M` = `main` 7bd7db8a。`R` = `M` から 6e3b9774・02de338d のコード（`worker.rs`・`forge-db` の `merge_queue/mod.rs`）を d20e480f に戻したもの（3edd3faf より後にこの 2 つのファイルを変えたコミットは無い）。
バイナリは worktree ごとに別の `CARGO_TARGET_DIR` で作り、固有の文字列（`merge_queue_overlap_build`: M 1・R 0）で版を確かめた。
`x` の回は serve と worker で版を分けた（serve の版 / worker の版）。

| 回（順） | rr1 | rm1 | xsm1 | xsr1 | rm2 | rr2 | xsr2 | xsm2 | rr3 | rm3 |
|---|---|---|---|---|---|---|---|---|---|---|
| 版（serve / worker） | R | M | M / R | R / M | M | R | R / M | M / R | R | M |
| 捌く速さ（/分） | **138.4** | 111.8 | **132.5** | 101.4 | **136.3** | 96.0 | **122.5** | 83.0 | **120.3** | 88.5 |
| prepare 1 回 p50（ms） | 1208 | 1459 | 1220 | 1598 | 1230 | 1669 | 1290 | 2046 | 1367 | 1648 |

続けて ABBA（bm1 M 101.3、br1 R 129.3、br2 R 96.7、bm2 M 120.1）と、同じ `M` だけの A/A（aa4 115.4 → すぐ後の aa5 74.9、prepare p50 1376 → 2494 ms）。全 19 回で `verdict`・`integrity` は ok。

- **続けて測った 2 回では、版に関係なく 1 回目が速い**（10 回で 5 組すべて、差 +27〜+40/分）。同じバイナリの A/A でも 115 → 75/分と、§13 と同じ形（prepare も組み立ても最初から遅い、仕事の数は同じ）になる。
- 版の効き目は順を揃えると **R − M ≈ −1.5/分**（1 回目の枠: R 129.3・M 128.2、2 回目の枠: R 96.4・M 100.5）。順の効き目は ≈ +30/分。worker だけ版を替えた `x` の回も同じ（worker R 132.5・83.0、worker M 101.4・122.5）。**3edd3faf のコードは深さ 1 を遅くしていない**。
- §13 は 6 組のうち 5 組で d20e480f を先に測っていた（`o` / `n` も `o` が先）。そのため順の効き目と版の違いを分けられなかった。逆の順の組（`r`）は 1 組だけで、この揺れ（±30/分）の中では決め手にならない。

**仕組み（わかったことと、わからないこと）**: 回と回の間に残る仕事は見えなかった。typeperf（2 s ごと）では、各回の終わりの 60 s の待ちで CPU 4 %、`MsMpEng` ほぼ 0、ディスクの書き込みも落ち着く。pgbench の 1 件のコミット 2.4 ms、`git rev-parse` 25 ms で、どちらも回の前と同じ。
回の中では Defender（`MsMpEng`）が 2.4〜2.7 コア、WSL の VM が 1.2〜1.3 コアを使う。速い回と遅い回で、この平均ははっきり違わない。交互になる元は分かっていない（この機械の外の周期の仕事か、回をまたぐ状態か）。
観測の道具も結果を動かす: 20 s ごとの pgbench と git のプローブ（と 5〜10 s ごとの PowerShell・pg の統計のサンプラー）を付けた A/A の 3 回（aa1〜aa3、aa3 は 6 分空けた後）は 84.7〜94.8/分だった。

**次の手**:
- 以後の負荷の A/B は、版ごとに 1 回目と 2 回目を同じ数にする（ABBA を 2 組以上）か、組ごとに順を無作為にする。比べる前に A/A を 1 組取る。サンプラーは比べる両方の版で同じにする（または付けない）。
- 深さ 1 の速さを決めているのは今も prepare（§11・§12）。3edd3faf を戻しても速くならない。
- 交互になる元を探すなら、回の間を 0・2・6 分にした A/A を交互に取る（今回は 6 分空けた 1 回が 115/分、すぐ後の回が 75/分）。

片づけ: serve・worker・サンプラーは記録した PID だけを止めた。`D:/APP/gs-target-regr`・`D:/APP/gs-target-regr-main`・`D:/APP/gs-ab-env`・worktree `D:/APP/GitStation-wt-regr-main` は消した。今回の DB（`forge_ab_*`、`forge_rg_probe`）と §13 の `forge_ab_p3ed` は DROP した。結果はリポジトリに入れていない（作業のスクラッチ `ab-results` だけ）。

## 15. A/B: prepare の ref の読みを 1 回にまとめた後（ブランチ `perf/git-prepare-ref-reads` 9cf9b3f2、2026-11-29）

**変えたこと**（ADR-0037 追記 2026-11-29 d）: prepare の初めに source・target・`refs/merge-requests/<iid>` を `for-each-ref` 1 回で読み、
後の段（refresh・mergeability・risk・spec）に渡す。書いた ref（版の ref・merge ref）は今まで通り git を読み直す。
あわせて、同じコミットの木の一覧（`ls-tree -r`）を取っておき、`.forge/doctypes` などの一覧はそこから選ぶ。merge base は逆の順でも 1 つなら答える。

**prepare 1 回の git の起動**（実 git のテスト、負荷試験と同じ形の文書の MR 1 本目）: **27 → 18 回**。
`for-each-ref` 7 → 2、`ls-tree` 7 → 4、`merge-base` 2 → 1。負荷試験の中（ブランチの worker の `*_git_spawns`、task-local の下限）は 1 回あたり **15.0**（refresh 3.0・mergeability 6.9・checks 5.1）。

**条件**: §13・§14 と同じ（`a-burst`、文書 200 本、深さ 1、レーン on、窓 1000 ms、`RUST_LOG=info,forge_db=debug`、1 回ごとに新しい DB と保存先、回の間 10 s）。
`A` = `main` 25dd15af、`B` = 9cf9b3f2。release のバイナリは worktree ごとに別の `CARGO_TARGET_DIR` で作り、md5 と固有の文字列（`read_ref_snapshot`: A 0・B 2）で版を確かめた。
§14 の教えの通り、まず A/A を 1 組、続けて ABBA と BAAB（版ごとに 4 回、1 回目と 2 回目を同じ数）。全 10 回で 200/200 マージ、`verdict`・`integrity` は ok、エラーコード 0。

| 回（順） | rfa1 | rfa2 | rfm1 | rfb1 | rfb2 | rfm2 | rfb3 | rfm3 | rfm4 | rfb4 |
|---|---|---|---|---|---|---|---|---|---|---|
| 版 | A | A | A | B | B | A | B | A | A | B |
| 捌く速さ（`drain.per_min`、/分） | 122.5 | 95.7 | 129.7 | 104.8 | 141.3 | 109.9 | 69.6 | 119.3 | 84.1 | 121.1 |
| prepare 1 回 p50（ms） | 1302 | 1738 | 1219 | 1072 | 906 | 1422 | 1919 | 1373 | 2070 | 936 |
| 最後の prepare の終わり（s） | 79 | 114 | 78 | 77 | 81 | 85 | 133 | 81 | 123 | 65 |
| 投入→マージ p50（s） | 29.8 | 39.4 | 28.7 | 49.4 | 36.8 | 33.9 | 75.1 | 31.2 | 47.9 | 40.3 |
| 最初の作成→最後のマージ（s） | 108 | 141 | 109 | 124 | 122 | 122 | 194 | 111 | 164 | 107 |

| 版 | 捌く速さ 平均（/分） | prepare 1 回 p50 平均（ms） |
|---|---|---|
| A（rfm1〜4） | **110.8** | 1521 |
| B（rfb1〜4） | **109.2** | 1208 |
| 組ごとの差 B − A（rfm1/rfb1、rfb2/rfm2、rfb3/rfm3、rfm4/rfb4） | −24.9・+31.4・−49.7・+37.0、平均 **−1.6** | −147・−516・+546・−1134、平均 **−313（−21 %）** |
| A/A の差（rfa2 − rfa1） | −26.8 | +436 |

- **prepare 1 回は速くなった**（4 組のうち 3 組で −10〜−55 %。速くならなかった 1 組は rfb3 で、その回は全体が遅い回だった）。
- **捌く速さは変わらない**（平均の差 −1.6/分。A/A の差 −26.8/分のほうが大きい）。この機械の揺れ（±30/分）の中で、効き目は見えない。
- 投入→マージ p50 は 4 組のうち 3 組で B が長い（+3〜+44 s）。prepare が早く終わったぶん、MR は早くキューに入り、キューで待つ。
  深さ 1 では、prepare の後ろの**キュー（組み立て + 着地）が次の詰まり**になったと読める（確かめてはいない）。
  `drain.per_min` は最後の作成から数えるので、作成が遅い回（rfb2 の最後の作成 37 s）は高く出る。最初の作成→最後のマージでも差は見えない（A 109〜164 s、B 107〜194 s）。

**次の手**:
- 深さ 1 のキューの区間（`build_ms`・`land_ms`・1 周）を A/B の回で比べて、詰まりがキューに移ったかを確かめる。移っていれば、prepare をさらに削っても速くならない。深さ 2 の A/B も同じ手順で取る。
- prepare に残る起動（MR あたり ≈ 15）は mergeability の merge-tree・commit-tree・`.forge-ci.yml`・merge ref の読みと書きと、checks の diff-tree・head の一覧・`git grep`。conflict_scan と確かめ直しのジョブの `for-each-ref` は今回の外。

片づけ: serve と worker は記録した PID だけを止めた（`refs-ab-run.sh` の中）。`D:/APP/gs-target-refs`・`D:/APP/gs-target-refs-abmain`・`D:/APP/gs-ab-env-refs`・
detached の worktree `D:/APP/GitStation-wt-abmain-refs` は消した。今回の DB（`forge_ab_rf*` 10 個）は DROP した。結果はリポジトリに入れていない（作業のスクラッチ `ab-results` の `main-rf*.log`・`a-burst-rf*.json(l)` だけ）。

## 16. A/B: キューの組み立てと着地の git の起動をまとめた後（ブランチ `perf/git-queue-build-land-spawns` ecf0b4b9、2026-11-29）

**変えたこと**（ADR-0037 追記 2026-11-29 e）: 組み立ての isolation の差分・承認の読み（差分・試しのマージ・範囲・CODEOWNERS）を
`diff-tree --stdin`・`merge-tree --stdin`・列車の `rev-list --parents` 1 回の歩きでまとめ、歩きを着地の記録（各段のコミットの一覧と
merge commit の範囲）に使う。列車の段（merge-tree → commit-tree）は 1 件ずつのまま。マージの結果・断り・CAS・1 版の決まり・doc-lint は同じ。

**起動の数**（実 git のテスト、文書 8 本）: 組み立て 53 → **25**（6N + 5 → 2N + 9。target が動いた後は 2N + 12）、ロックの下 28 → **4**（3N + 4 → 4）。
負荷試験の中（`batch_built` / `batch_landed` の `git_spawns`）: A の大きさ 32 の組み立て 229〜261 回・着地 100〜101 回、B は大きさ 28 で 68 回・5 回。

**条件**: §15 と同じ（`a-burst`、文書 200 本、レーン on、窓 1000 ms、`RUST_LOG=info,forge_db=debug`、1 回ごとに新しい DB と保存先、回の間 10 s）。
`A` = `main` 9a97b654、`B` = ecf0b4b9。release のバイナリは worktree ごとに別の `CARGO_TARGET_DIR` で作り、md5 と固有の文字列
（`approval_batch_unread`: A 0・B 1）で版を確かめた。深さごとに A/A を 1 組、続けて ABBA（§14 の教え）。

| 回（順） | sa1 | sa2 | sm1 | sb1 | sb2 | sm2 | sd1 | sd2 | sdm1 | sdb1 | sdb2 | sdm2 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 版・深さ | A・1 | A・1 | A・1 | B・1 | B・1 | A・1 | A・2 | A・2 | A・2 | B・2 | B・2 | A・2 |
| 捌く速さ（/分） | 136.0 | 102.5 | 136.9 | 91.2 | 101.8 | 117.1 | 85.9 | 72.1 | 90.1 | 83.6 | 63.7※ | 110.7 |
| バッチの数・大きさ p50 | 8・32 | 8・32 | 8・32 | 35・5 | 42・2 | 8・32 | 10・32 | 39・4 | 9・32 | 64・3 | 69・2 | 17・12 |
| 組み立て / 着地の起動（MR あたり） | 7.6 / 3.2 | 7.5 / 3.2 | 7.8 / 3.2 | 4.1 / 0.9 | 4.4 / 1.1 | 7.7 / 3.2 | 8.1 / 3.2 | 8.8 / 3.9 | 7.9 / 3.2 | 5.5 / 1.5 | 5.8 / 1.5 | 8.2 / 3.4 |
| 1 件あたり `lock_wait_ms` + `land_ms` | 132 | 172 | 133 | **93** | **84** | 148 | 334 | 229 | 311 | **125** | **178** | 178 |
| 投入→マージ p50（s） | 37.5 | 48.2 | 36.3 | **4.2** | **3.8** | 44.7 | 49.7 | 7.2 | 48.8 | **2.3** | **3.3** | 14.4 |
| prepare の後→投入 p50 / p95（s） | 0.6 / 16 | 0.6 / 7.6 | 0.5 / 16 | **12.9 / 69.5** | **31.5 / 74.9** | 0.6 / 15.1 | 1.1 / 32 | 21.7 / 72.6 | 1.0 / 36.7 | **32 / 87** | **38 / 144** | 0.6 / 27.7 |

| 深さ | A 平均 | B 平均 | 組ごとの差 B − A | A/A の差 |
|---|---|---|---|---|
| 1 | 127.0 | **96.5** | −45.7（A が先）・−15.3（B が先） | −33.5 |
| 2 | 100.4 | **73.7** | −6.5（A が先）・−47.0（B が先） | −13.8 |

※ sdb2 は 200 本中 199 本で `verdict` NG（`!101 did not merge`）。DB では !101 は 1 回だけ、正しい土台（その時の main `a584a8b4`）に
`applied` で着地していた（12:27:28）。道具の待ち（生きたエントリーが 90 s 無く、さらに 60 s 現れなければ打ち切る）が約 13 s 先に終わった。
マージの誤りではなく、下の「投入の遅れ」の一番長いもの。ほかの 11 回は 200/200、全 12 回で `integrity` ok、エラーコード 0
（`FG-REPO-0005` 2 件は A も同じ数で、道具の確かめ）。

- **キューは速く、安くなった**: 1 件あたりのロック＋着地は 132〜172 → 84〜93 ms（深さ 1）、229〜334 → 125〜178 ms（深さ 2）。
  投入→マージ p50 は 36〜50 s → 2〜4 s。MR あたりの起動は組み立て 7.5〜8.8 → 4.1〜5.8、着地 3.2〜3.9 → 0.9〜1.5
  （小さなバッチでも 1 回の着地は 4〜5 回の固定。目標 ≤ 15 ms からはまだ遠い: 残りは DB の決定と記録）。
- **捌く速さは下がった**（深さ 1 で −30/分、深さ 2 で −27/分。順をそろえても両方の組で B が低い。A/A の揺れ −14〜−34/分と同じ桁だが、
  4 組とも同じ向き）。仕組み: キューが入ってくる速さに追いつき、列車が小さくなった（大きさ p50 32 → 2〜5、着地 8 → 35〜69 回）。
  着地のたびに target が動き、自動マージが待つ MR の mergeability が古くなるので、**prepare の後→投入が p50 0.6 s → 13〜38 s** に延びた
  （確かめ直しの回数は 448〜486 と A の 460〜558 と同じ: 回数ではなく、答えが着地の間隔より遅い）。A でも深さ 2 で列車が小さくなった回
  （sd2: 39 バッチ、72.1/分）は同じ形なので、版の欠陥ではなく「速いキュー × 着地ごとの確かめ直し」の形。

**次の手**（直していない）:
- 文書のキューに「列車を貯める窓」を置く（前の着地から数秒以内なら、組み立てを少し待って大きなバッチにする）。着地の回数が減れば
  確かめ直しの古さも減る。または、自動マージが文書の MR を mergeability の答えを待たずに投入する（列車の試しのマージが衝突を断る）。
- その上で深さ 1 / 2 を同じ手順で測り直す。この変更だけを `main` に入れると、この負荷では捌く速さが下がる。

片づけ: serve と worker は記録した PID だけを止めた（`s10b-ab-run.sh` の中）。`D:/APP/gs-target-s10b`・`D:/APP/gs-target-s10b-abmain`・
`D:/APP/gs-ab-env-s10b`・detached の worktree `D:/APP/GitStation-wt-abmain-s10b` は消した。今回の DB（`forge_ab_s*` 12 個）は DROP した。
結果はリポジトリに入れていない（作業のスクラッチ `ab-results` の `s10b-*.log`・`a-burst-s*.json(l)` だけ）。

## 17. A/B: 文書のキューに列車を貯める窓を置いた後（ブランチ `perf/git-queue-build-land-spawns` ef059d58、2026-11-29）

**変えたこと**（ADR-0037 追記 2026-11-29 f）: worker が文書のバッチを組み立てた・着地させたすぐ後（窓の中）は、並ぶエントリーが
文書のバッチの上限（32）より少なければ次のバッチを組み立てない（手番 `gathering`、git も書き込みも無し、キューは窓の終わりに来る）。
キー `merge_queue.doc_train_window_ms`（既定 2000、`0` で窓なし）。§16 の「次の手」の 1 つ目。

**条件**: §15・§16 と同じ（`a-burst`、文書 200 本、レーン on、窓 1000 ms の mergeability の束ね、`RUST_LOG=info,forge_db=debug`、
1 回ごとに新しい DB と保存先、回の間 10 s）。`A` = `main` 9a97b654、`B` = ef059d58（追記 e + f）で `doc_train_window_ms = 2000`。
release のバイナリは md5 と固有の文字列（`train_gathering`: A 0・B 1）で版を確かめた。A/A を 1 組（深さ 1）、続けて深さ 1 と 2 の ABBA。
最初の `wa1` は、止めた前の試みの作業ディレクトリが残っていて道具の種まき（`git commit`）で落ちた（製品は動く前）ので数えない。

| 回（順） | wa2 | wm1 | wb1 | wb2 | wm2 | wdm1 | wdb1 | wdb2 | wdm2 |
|---|---|---|---|---|---|---|---|---|---|
| 版・深さ | A・1 | A・1 | B・1 | B・1 | A・1 | A・2 | B・2 | B・2 | A・2 |
| 捌く速さ（`drain.per_min`、/分） | 96.4 | 134.6 | 141.9 | **265.7** | 114.6 | 73.3 | **197.1** | 132.8 | 97.2 |
| 最初の作成→最後のマージ（s） | 138 | 125.6 | 96.5 | 92.2 | 115 | 185.3 | 71.1 | 108.5 | 133.6 |
| バッチの数・大きさ p50 | 8・32 | 8・32 | 12・22 | 8・32 | 8・32 | 12・17 | 9・23 | 11・20 | 36・4 |
| 組み立て / 着地の起動（MR あたり） | 7.5 / 3.2 | 7.6 / 3.2 | 2.7 / 0.3 | 2.5 / 0.2 | 7.5 / 3.2 | 7.9 / 3.3 | 2.5 / 0.2 | 2.6 / 0.3 | 8.7 / 3.8 |
| 1 件あたり `lock_wait_ms` + `land_ms` | 174 | 151 | **52** | **43** | 157 | 328 | **45** | **51** | 226 |
| `build_ms` p50（ms） | 10738 | 8632 | 3373 | 3924 | 9339 | 13392 | 3175 | 5237 | 1875 |
| 投入→マージ p50（s） | 51.7 | 38.8 | 11.4 | 10.7 | 43.8 | 51.2 | 11.2 | 14.9 | 8.4 |
| prepare の後→投入 p50 / p95（s） | 0.8 / 6.8 | 0.6 / 13.9 | 0.7 / 23.5 | 0.6 / 22.4 | 0.6 / 5.6 | 1.6 / 42.4 | 0.6 / 24.4 | 1.0 / 32.9 | 1.0 / 61.5 |

| 深さ | A 平均 | B 平均 | 組ごとの差 B − A | A/A の差 |
|---|---|---|---|---|
| 1 | 124.6 | **203.8** | +7.3（A が先: wm1/wb1）・+151.1（B が先: wb2/wm2） | +38.2（wa2 → wm1） |
| 2 | 85.3 | **165.0** | +123.8（A が先: wdm1/wdb1）・+35.6（B が先: wdb2/wdm2） | — |

全 9 回で 200/200 マージ、`verdict`・`integrity` は ok、エラーコード 0（`summary.error_codes` が空）。

- **捌く速さは上がった**: 深さ 1 で +79/分（+64 %）、深さ 2 で +80/分（+93 %）。4 組とも B が上で、深さ 1 の A が先の組（+7.3）
  だけが A/A の揺れ（38）より小さい。最初の作成→最後のマージでも B が短い（深さ 1: 92〜97 s 対 115〜126 s、深さ 2: 71〜109 s 対 134〜185 s）。
- **列車の大きさが戻った**: §16 の B（窓なし）の大きさ p50 2〜5・35〜69 バッチ → 20〜32・8〜12 バッチ。prepare の後→投入 p50 は
  0.6〜1.0 s（§16 の B は 13〜38 s）で、A と同じ。
- **キューは追記 e の安さを保つ**: 1 件あたりのロック＋着地 43〜52 ms（A 151〜328 ms）、着地の起動は大きさに依らず 5 回、
  投入→マージ p50 11〜15 s（A 39〜52 s。窓の待ちを含む）。目標 ≤ 15 ms にはまだ遠い（残りは DB の決定と記録）。
- prepare の後→投入 p95 は B で 22〜33 s（A 6〜62 s）。窓の間に着地が減るぶん、1 回の着地の後の確かめ直しの山は大きい。
- 窓の値は 2000 ms の 1 つだけ測った（両方の深さで勝ったので、ほかの値は試していない）。

**次の手**:
- このブランチ（追記 e + f）は `main` に入れてよい（上の A/B）。既定の窓 2000 ms のまま。
- 次の詰まりは作成→投入（p50 は A 28〜64 s、B 30〜46 s。多くは prepare の始まりの待ち）。prepare のレーンの数と自動マージの確かめ直しを見る。

片づけ: serve と worker は記録した PID だけを止めた（`s11-ab-run.sh` の中、止めた前の試みも PID で）。`D:/APP/gs-target-s11`・
`D:/APP/gs-ab-env-s11`・detached の worktree `D:/APP/GitStation-wt-abmain-s11` は消した。今回の DB（`forge_ab_w*` 10 個）は DROP した。
結果はリポジトリに入れていない（作業のスクラッチ `ab-results` の `s11-*.log`・`a-burst-w*.json(l)` だけ）。

## 18. 400 本での測定と、prepare を速くする試み（ブランチ `perf/core-merge-load-s12`、2026-11-29〜30）

**結論**: `main`（3f43a976）は `a-burst` 400 本で **≈ 150〜215/分**（目標 400/分の半分前後）。詰まりは今も **prepare**。
試した直し（prepare の小段を重ねる + git の起動を blocking の池に移す）は A/B で**負けた**。**`main` に入れないこと（NOT recommended）**。
ブランチに残すのは道具のつまみ（`GS_LT_BURST_N`）と、この節・ADR-0037 の追記 g だけ（コードは c4ae9790 で戻した）。
全 17 回で `integrity` ok。エラーコードは 1 回（ブランチの rdb1、`FG-DOC-0009` 6 本）だけで、ほかの 16 回は 0。

**条件**: §15〜§17 と同じ（文書、レーン on、mergeability の束ね 1000 ms、列車の窓 2000 ms、`RUST_LOG=info,forge_db=debug`、
1 回ごとに新しい DB と保存先、回の間 10 s）。違いは `GS_LT_BURST_N=400`（`run-all.sh` の新しいつまみ、既定 200）。
バイナリは同じ worktree・同じ `CARGO_TARGET_DIR` の release で、版ごとに写して md5 で分けた（main `cbfb0bf0`、重ね `f7964588`、
重ね + 起動 `6d1102d4`）。待ち受けは 127.0.0.1:39481。

### 18.1 どこで時間を使っているか（`main`、プローブ付きの p1 = 深さ 1・p2 = 深さ 2）

| 項目 | p1 | p2 |
|---|---|---|
| 捌く速さ / 最初の作成→最後のマージ | 165.8/分 / 186.9 s | 146.2/分 / 197.0 s |
| 最後の作成 / 最後の prepare の終わり | 44 s / 164 s | 31 s / 163 s |
| 作成→prepare の始まり p50 / p95 | 69 / 118 s | 65 / 126 s |
| prepare 1 回（平均）: refresh / mergeability / checks / 全体 | 307 / 561 / 569 / 1438 ms | 276 / 544 / 535 / 1356 ms |
| prepare の git の起動（1 回、refresh / mergeability / checks） | 3.0 / 7.0 / 5.0 | 同じ |
| prepare の同時の数（平均、上限 4） | 3.51（4 本の時間が 71 %） | 3.33 |
| prepare の後→投入 p50 / p95 | 0.8 / 21 s | 0.8 / 24 s |
| 投入→マージ p50 | 15.0 s | 14.6 s |
| バッチ・大きさ p50・`build_ms` p50・着地 p50 | 16・32・4.8 s・1.2 s | 17・26・4.5 s・1.0 s |
| キューの起動（MR あたり、組み立て / 着地） | 2.48 / 0.20 | 2.50 / 0.21 |
| 1 件あたりのロック＋着地 | 45 ms | 41 ms |
| キューが働いている割合（組み立て＋着地 ÷ キューの窓） | 53 %（1 バッチ 6.0 s） | 52 % |
| `pg_stat_activity`（2 s ごと、117 回）: Lock 待ち / idle in transaction | 16 / 245 行 | 33 / 332 行中 |
| CPU（終わりまで、60 s の待ちを含む） | worker 128 s・serve 73 s | worker 124 s・serve 66 s |

- **prepare が詰まり**: 400 本 × 1.4 s を 4 本の枠で回すので、最後の prepare の終わりは作成の終わりの約 120 s 後。キューは半分の時間
  休んでいる。同じ回の worker のほかのジョブ: `ci.pipeline_create` 481、`merge_request.conflict_scan` 400、`check.spec_drift` 368、
  `search.index_documents` 329、`merge_request.mergeability` 280（どれも残りの一般の枠 1 つで回る）。
- DB のロックの待ちは少ない（Lock 16〜33 行、`projects ... FOR KEY SHARE` の tuple / transactionid）。idle in transaction の多くは
  refs のロック（`merge_request_refs:` の advisory lock と `SELECT 1` の生存確認）で、git の間に接続を持っている。
- **設定だけの実験 c6**（深さ 1、`worker_prepare_slots = 6`・`worker_job_concurrency = 6`・`write_max_connections = 24`、1 回）:
  prepare の同時の数 8.8、1 回 1.78 s、最後の prepare の終わり 81 s、作成→prepare の始まり p50 26 s。ただし捌く速さは 210.3/分
  （全体 144 s）で、`main` の速い回（210〜215/分、全体 129〜136 s）と同じ。prepare の後→投入 p95 が 60 s に延び、
  投入→マージ p50 も 24 s。prepare を広げると、その後ろ（確かめ直しとキュー）が次の詰まりになる。

### 18.2 試したこと（ADR-0037 追記 g）

1. d91aafae: prepare の小段 2（mergeability）と小段 3・4（検査）を、小段 1 の後に同じタスクで同時に走らせる（`tokio::join!`、
   どちらも最後まで走る）。実 git の prepare の試験 15 本は pass（初めは Windows の試験のスタックが溢れた。`Box::pin` を
   非同期でない関数の中で作って直した。mistake-memory の 0xc00000fd と同じ形）。
2. a1da86c2: 1. の A/B で小段がそれぞれ約 2 倍に延びたので、`Command::spawn()` を `spawn_blocking` に移した（captured と stream）。
   forge-git の試験 440 本 pass。

### 18.3 A/B（`a-burst` 400 本。A = `main`、B = ブランチ）

| 回（順） | 版・深さ | 捌く速さ（/分） | 全体（s） | 最後の作成（s） | 作成 p50（ms） | prepare 1 回（ms） | 重ねた小段 m / c（ms） | 同時の数 |
|---|---|---|---|---|---|---|---|---|
| qa1 | A・1 | 149.2 | 189.9 | 28 | 2221 | 1290 | 507 / 517 | 3.24 |
| qa2 | A・1 | 151.1 | 180.3 | 22 | 1328 | 1025 | 381 / 429 | 3.43 |
| qm1 | A・1 | 160.9 | 174.4 | 24 | 2067 | 1235 | 477 / 497 | 3.42 |
| qb1 | 重ね・1 | 144.4 | 217.0 | 49 | 4108 | 1468 | 1013 / 1046 | 3.01 |
| qb2 | 重ね・1 | 135.3 | 214.3 | 36 | 2879 | 1284 | 877 / 916 | 2.89 |
| qm2 | A・1 | 213.3 | 135.7 | 19 | 1308 | 1025 | 379 / 436 | 3.34 |
| rm1 | A・1 | 210.6 | 132.3 | 19 | 1548 | 1038 | 395 / 431 | 3.40 |
| rb1 | 重ね+起動・1 | 189.9 | 156.1 | 28 | 2376 | 959 | 643 / 614 | 2.84 |
| rb2 | 重ね+起動・1 | 264.2 | 150.7 | 57 | 1583 | 1069 | 734 / 669 | 3.29 |
| rm2 | A・1 | 203.5 | 139.2 | 20 | 1674 | 1087 | 408 / 453 | 3.45 |
| rdb1 | 重ね+起動・2 | 314.6※ | 179.4 | 102 | 2569 | 1423 | 1022 / 902 | 3.44 |
| rdm1 | A・2 | 196.7 | 142.6 | 19 | 1566 | 1130 | 420 / 471 | 3.40 |
| rdm2 | A・2 | 215.4 | 129.1 | 18 | 1448 | 1023 | 378 / 425 | 3.42 |
| rdb2 | 重ね+起動・2 | 160.7 | 195.4 | 44 | 3587 | 1362 | 950 / 861 | 3.15 |

※ 394/400 マージ、`verdict` NG（作成の 503 `FG-DOC-0009` 6 本: 文書の改訂の確かめが負荷で時間切れ、何も作らずに断る正しい形）。
`integrity` は ok。ほかの 13 回は 400/400、`verdict`・`integrity` ok、エラーコード 0。

| 組 | 捌く速さ A / B 平均（/分） | 全体 A / B 平均（s） |
|---|---|---|
| A/A（qa1 → qa2） | 149.2 → 151.1（差 +1.9） | 189.9 → 180.3 |
| 重ねだけ、深さ 1（ABBA） | 187.1 / **139.9** | 155.1 / **215.7** |
| 重ね + 起動、深さ 1（ABBA） | 207.1 / 227.1 | 135.8 / **153.4** |
| 重ね + 起動、深さ 2（BAAB） | 206.1 / 237.7 | 135.9 / **187.4** |

- **B は全体の時間でどの組も負け**。捌く速さで B が上に出たのは rb2・rdb1 の 2 回だけで、どちらも serve の作成が遅れて最後の作成が
  57・102 s（A は 18〜20 s）になり、`drain.per_min` の数え始めが後ろにずれた回。**作成の速さが版で変わるときは `drain.per_min` で
  比べてはいけない**（全体の時間か、最初の作成からのマージ数/分で比べる）。
- 重ねた小段はそれぞれ 1.5〜2.5 倍に延び、prepare 1 回は縮まない。起動を blocking の池に移しても同じ。B では serve の作成
  （p50 1.3〜1.7 → 1.6〜4.1 s）とキューの組み立て（`build_ms` p50 4.2〜4.5 → 4.2〜8.4 s）も遅い。
  **この機械では、git の起動の総量（`CreateProcess` と Defender）が限り**で、worker の中で git を同時に増やす手は、serve の仕事を
  遅くするだけ（c6 で枠を 9 本にしても捌く速さが変わらないのと同じ形）。
- `main` の 1 回ずつの揺れは 400 本でも大きい（深さ 1 の 6 回で 149〜213/分、全体 132〜190 s）。§14 の順の効果も見える
  （qa1 → qa2 → qm1 は遅い 3 回、後半の A は速い）。

### 18.4 次の手

- 目標 400/分には、この機械では **git の起動の回数**を減らすのが本筋。MR あたりの起動は prepare 15 回 + キュー 2.7 回 + ほかのジョブ
  （`conflict_scan`・`spec_drift`・`ci.pipeline_create`・`search.index_documents`、MR あたり約 4 本のジョブ）。まずジョブごとの
  起動の数を `forge_git::spawn=debug` で数え、文書の MR で要らないジョブ（例: `.forge-ci.yml` の無い木の `ci.pipeline_create`、
  文書だけの MR の `spec_drift`）を減らす。
- Linux（本番の形、Defender なし、`fork`/`exec`）で同じ A/B を取る。Windows のこの機械の数字は起動の重さに引きずられている。
- 比べる指標は `span_s`（最初の作成→最後のマージ）を主にし、`drain.per_min` は作成の速さが同じときだけ使う。

片づけ: serve と worker は記録した PID だけを止めた（`s12-run.sh` の中）。今回の DB（`forge_ab_p1`・`p2`・`c6`・`q*`・`r*`、17 個）は
各回の終わりに DROP し、`D:/APP/gs-ab-env-s12/<TAG>` も各回で消した。`D:/APP/gs-target-s12` は最後に消す。結果（JSON・JSONL・
serve / worker のログ・`pg_stat_activity` の記録）はリポジトリに入れていない（作業のスクラッチ `ab-results` の `s12-*`・`a-burst-[pqrc]*`・
`serve-*`・`worker-*` だけ）。レビューの MEDIUM の直し（採らないコードの分）は差分だけスクラッチ `s12-review-fixes-unmeasured.diff` に置いた。

## 19. 文書の MR の周りの仕事: git の起動を数えて、まとめる（ブランチ `perf/core-doc-mr-jobs`、2026-11-30）

**結論**: 周りのジョブ（S12 の言う「MR あたり約 4 本」）の git の起動は MR あたり 48 回のうち **約 6 回**だけ。そのうち実際に起動するもの
3 つ（衝突の予測・merge result の掃除・検索の索引）をまとめた（ADR-0037 の追記 h、コード 17eb2426）。**MR あたりの起動は
47.0 → 44.8（−4.7 %、4 回とも `main` の 6 回すべてより少ない）**、`span_s` は揺れの中（変わらない）。消したチェックや機能は無い。
全 11 回で `integrity` ok・`verdict` ok・400/400 マージ・エラーコード 0。**入れてよい（小さい改善）。捌く速さを上げる手ではない。**

**条件**: §18 と同じ（`a-burst` 400 本、文書、レーン on、mergeability の束ね 1000 ms、列車の窓 2000 ms、1 回ごとに新しい DB と保存先、
回の間 10 s）。違い: `RUST_LOG=info,forge_db=debug,forge_git::spawn=debug`（全回。起動を 1 本ずつ数える）、待ち受け 127.0.0.1:39491、
DB `forge_s13_<TAG>`。バイナリは同じ worktree・`CARGO_TARGET_DIR=D:/APP/gs-target-s13` の release を版ごとに写して md5 で分けた
（main `a59c2ce4`（f4a00034）、測定用 `075b58be`（main + ジョブごとの数え、コミットしない）、ブランチ `7f419d97`（17eb2426）。
ブランチだけが文字列 `documents_coalesced` を持つ）。数えは「最初の作成→最後のマージ」の窓の中の `forge.git.spawn`（serve + worker）。

### 19.1 どこで起動しているか（測定用の版、pr1、深さ 1、span 124.1 s）

| 仕事 | 回数 | 起動 / 回 | 起動 / MR | 1 回の時間 |
|---|---|---|---|---|
| `merge_request.prepare`（3 つの小段の数えの和） | 400 | 15.1 | **15.1** | 945 ms |
| `merge_request.mergeability`（着地の後の確かめ直し） | 249 | 8.2 | **5.1** | 392 ms |
| `merge_request.conflict_scan`（215 回は MR が閉じた後で git なし） | 400 | 3.2 | 3.2 | 146 ms |
| mergeability の掃除（sweep の `prune_merge_results`、1 件 `for-each-ref` + `update-ref`） | 400 件 | 約 2 | 約 2 | — |
| `search.index_documents`（着地の 1 件ごとの push で 1 本、11 本だけが書いた） | 262 | 1.1 | 0.7 | 40 ms |
| `check.spec_drift` | 302 | 0.0 | 0.0 | 12 ms |
| `ci.pipeline_create`（main への着地ごと、`.forge-ci.yml` 無し → `no_definition`） | 414 | 0.0 | 0.0 | 3 ms |
| serve 全体（MR の作成、キューの組み立て・着地、列車の risk・doc-lint、自動マージ） | — | — | **21.5** | — |
| 合計（serve + worker、窓の中） | | | **48.0** | |

- `spec_drift` と `pipeline_create` の `small_file` は長く生きる `cat-file --batch` が答えるので**起動しない**。消しても起動は減らない
  （claim と DB の 1〜2 文だけ）ので触らない。S12 の「文書の MR で要らないジョブを減らす」の候補はこの 2 つだったが、外れ。
- serve の 21.5 のうちキューのバッチの間に 17（`ls-tree` 4.7・`diff-tree` 4.4・`rev-list` 3.4・`merge-tree` 1.5・`commit-tree` 1.0 / MR）。
  キュー自身の `git_spawns`（組み立て 2.4 + 着地 0.2）に入らない分が約 14: 列車の段ごとの risk（`assess_train`）・doc-lint・自動マージの
  読み。ここと prepare が次の本筋。

### 19.2 A/B（A = `main`、B = ブランチ。A/A の後に深さ 1 の ABBA、深さ 2 の ABBA）

| 回（順） | 版・深さ | `span_s` | 全体 /分 | `drain.per_min` | 最後の作成（s） | 起動 / MR | serve / worker | worker `update-ref` / `for-each-ref` | 検索の索引のジョブ | prepare p50（ms） |
|---|---|---|---|---|---|---|---|---|---|---|
| aa1 | A・1 | 157.4 | 152.5 | 174.5 | 20.2 | 46.43 | 21.1 / 25.3 | 1388 / 2262 | 319 | — |
| aa2 | A・1 | 184.4 | 130.1 | 150.0 | 29.2 | 47.16 | 21.5 / 25.7 | 1389 / 2320 | 409 | — |
| m1 | A・1 | 127.8 | 187.9 | 220.1 | 19.1 | 47.87 | 21.2 / 26.6 | 1418 / 2294 | 265 | 913 |
| b1 | B・1 | 221.4 | 108.4 | 132.8 | 41.1 | **45.87** | 20.9 / 25.0 | 1067 / 1973 | 94 | 1657 |
| b2 | B・1 | 127.9 | 187.7 | 214.2 | 19.2 | **45.18** | 21.3 / 23.9 | 1023 / 1763 | 104 | 931 |
| m2 | A・1 | 161.3 | 148.8 | 173.9 | 23.7 | 46.62 | 20.8 / 25.8 | 1405 / 2306 | 353 | 1115 |
| dm1 | A・2 | 179.8 | 133.5 | 160.6 | 30.7 | 46.39 | 21.0 / 25.4 | 1382 / 2285 | 330 | 1321 |
| db1 | B・2 | 127.8 | 187.8 | 225.8 | 23.9 | **43.52** | 21.5 / 22.0 | 929 / 1580 | 104 | 893 |
| db2 | B・2 | 183.9 | 130.5 | 156.1 | 30.6 | **44.72** | 21.1 / 23.6 | 1002 / 1799 | 77 | 1396 |
| dm2 | A・2 | 208.8 | 114.9 | 162.9 | 61.9 | 47.26 | 21.3 / 26.0 | 1394 / 2448 | 353 | 1730 |

| 組 | `span_s` A / B（s） | 組ごとの差 B − A | 起動 / MR A / B |
|---|---|---|---|
| A/A（aa1 → aa2） | 157.4 → 184.4 | +27.0 | 46.4 → 47.2 |
| 深さ 1（m1 b1 b2 m2） | 144.6 / 174.7 | +93.6（A が先）・−33.4（B が先） | 47.2 / 45.5 |
| 深さ 2（dm1 db1 db2 dm2） | 194.3 / 155.9 | −52.0（A が先）・−24.9（B が先） | 46.8 / 44.1 |

- **起動は減った**: B の 4 回（43.5〜45.9）は A の 6 回（46.4〜47.9）より全部少ない。減ったのは worker（掃除の `update-ref` と
  `for-each-ref`、検索の索引のジョブ 265〜409 → 77〜104）。serve は同じ（20.8〜21.5、変えていない）。
- 衝突の予測のキャッシュはほとんど当たらない（worker の `merge-base` / `diff-tree` は同じ桁）。走査は prepare の後で、相手の MR は
  まだ走査されておらず、先端も着地のたびに動くため。害は無い（メモリ 512 件）ので残した。
- **`span_s` は揺れの中**。b1 は prepare 1 回も 1.8 倍（1657 ms）で、変えていない serve の組み立て（`build_ms` p50 7.1 s、m1 は 4.0 s）も
  遅い。機械全体が遅い回（他の仕事）と読む。b1 を除いても B 3 回の平均 146.5 s と A 4 回の平均 169.4 s の差は A/A の揺れ（27 s）と同じ桁。
- `FG-DOC-0009`（作成の 503、文書の改訂の確かめが負荷で時間切れ、何も作らずに断る正しい形）の作り直しは A の aa2 32 回・dm1 3 回・
  dm2 55 回、B は 0。どれも作り直しで作れて、あきらめは 0（`summary.error_codes` は全回空）。

### 19.3 レビュー（database・silent-failure、差分だけ渡した）

CRITICAL なし。HIGH 1（silent-failure）: 掃除の 1 件ずつの戻りが最初の失敗でバッチ全体を止め、後ろの MR が永久に掃除されない
→ 直した（MR ごとの結果、止めるのはロックを失った時だけ、戻るのは `FG-GIT-0003` の時だけ）。MEDIUM: 行の削除の前にロックを
確かめ直す・1 文にまとめる（直した）、busy の MR の id を debug に（直した）。LOW: 検索のまとめに `run_after <= now()`（直した）、
同じ MR の 2 回のロック（重複を除いた）、毒された mutex（引き継ぐ）、キャッシュと `paths_max`（`with_limits` で別のキャッシュ）、
forge-db の試しロックの試験（足した）。採らなかった LOW: `(kind, payload->>'project_id') WHERE state='queued'` の部分索引
（マイグレーションが要る。いまは `jobs_ready_kind` で並ぶ文書のジョブだけを見る）。A/B のバイナリはこの直しの後（17eb2426）。

### 19.4 次の手

- serve の列車の段ごとの読み（約 14 / MR: 列車の risk の `assess_train`・doc-lint・自動マージ）を数え分けて、prepare がもう読んだもの
  （head の木、変わったパス）を使い回す。prepare の 15 / MR も同じ見方で。
- Linux（本番の形）で同じ A/B。この機械の 1 回ずつの揺れ（A/A で 17 %）は −5 % の差を見分けられない。

片づけ: serve と worker は記録した PID だけを止めた（`s13-run.sh` の中）。今回の DB（`forge_s13_*` 11 個）と `D:/APP/gs-ab-env-s13/<TAG>` は
各回の終わりに消した。worktree `D:/APP/GitStation-wt-s13` の `D:/APP/gs-target-s13` は最後に消す。結果（JSON・JSONL・serve / worker の
ログ・jobs の CSV）はリポジトリに入れていない（作業のスクラッチ `ab-results` の `s13-*`・`a-burst-{pr1,aa*,m*,b*,dm*,db*}*` だけ）。
測定用の数えの差分はスクラッチ `s13-profile.diff`（コミットしない）。

## 20. serve の起動を呼び手ごとに数えて、同じ承認の読みを取っておく（ブランチ `perf/core-train-reuse-prepare`、2026-11-30）

**結論**: §19 の「serve の列車の段ごとの読み 約 14 / MR」は**読み違い**だった。起動に呼び手の名札を付けて数えると、列車の段は
**3.9 / MR**、14 / MR は**自動マージの判定の承認の読み**（同じ (head, target の先端) の変わったパス・範囲・CODEOWNERS を、判定のたびと
`enqueue_auto` でもう 1 回）。この読みを object id をキーに取っておいた（ADR-0037 の追記 i）。**MR あたりの起動 44.5 → 34.8（−22 %、
4 回とも `main` の 6 回すべてより少ない）、serve は 21.3 → 12.3**。`span_s` は揺れの中（平均 156.2 → 138.9 s、組ごとの差は −38〜+19 s）。
マイグレーション・設定キー・エラーコードは無い。**入れてよい。**

**条件**: §19 と同じ（`a-burst` 400 本、文書、レーン on、mergeability の束ね 1000 ms、列車の窓 2000 ms、1 回ごとに新しい DB と保存先、
回の間 10 s、`RUST_LOG=info,forge_db=debug,forge_git::spawn=debug`）。待ち受け 127.0.0.1:39501、DB `forge_s14_<TAG>`。
バイナリは worktree `D:/APP/GitStation-wt-s14`・`CARGO_TARGET_DIR=D:/APP/gs-target-s14` の release を版ごとに写して md5 で分けた
（main `03732354`（2c63856d）、測定用 `b5c397ac`（main + 名札、コミットしない）、ブランチ `20aeb0c3`（308cfb1e）。ブランチだけが
文字列 `approval_reads_kept` を持つ）。数えは「最初の作成→最後のマージ」の窓の中の `forge.git.spawn`（serve + worker）。

### 20.1 serve の起動はどこか（測定用の版、p1、深さ 1、span 168.7 s、400/400）

測定用の版: `forge-git` の task-local の名札（`at_site`）を `forge.git.spawn` に載せ、HTTP の 1 件ごとの起動（`counting_spawns`）を
アクセスログに出し、serve のループ（キュー・自動マージ・マージのジョブ）とキューの段（`q.*`）に名札を付けた。差分はスクラッチ
`s14-profile.diff`（コミットしない）。

| 呼び手 | 起動 / MR | 中身 |
|---|---|---|
| 名札なし（自動マージの `JoinSet` の判定のタスク） | **14.1** | `rev-list` 5.0・`diff-tree` 4.0・`ls-tree` 4.0・`merge-tree` 0.8・`for-each-ref` 0.3 |
| HTTP（ほぼ `POST …/merge-requests`、1 件 4.25） | 4.3 | `ls-tree` 2.1・`cat-file` 1.0・`merge-base` 1.0・`for-each-ref` 0.2 |
| キューの列車の段（`q.step` 2.0・`q.risk` 1.0・`q.land` 0.2・`q.read_ahead` 0.2・`q.lint` 0.1・ほか 0.3） | **3.9** | `merge-tree` + `commit-tree`（列車を作る仕事）・列車の risk の `diff-tree` 1 / 段 |
| 合計 | 21.5 | （§19 の 21.5 と同じ） |

- `AutoMerger::scan` は check の完了などで 1 つの MR を何度も判定し、risk が出た後の判定ごとに `status_of` → `ReviewGit::reads`
  （変わったパス・範囲・CODEOWNERS の 3 回、merge result が無ければ `merge-tree` も）。`Verdict::Enqueue` ならロックの下の
  `enqueue_auto` が同じ (head, 先端) をもう 1 回読む。CODEOWNERS は先端だけで決まるので、同じ先端の上の 32 本でも同じ読み。
- prepare（worker）の答えの使い回しではなく、serve の中の繰り返し。DB に置く案は採らなかった（ADR-0037 追記 i の「決めたこと」）。

### 20.2 変えたこと（ADR-0037 の追記 i、コード 308cfb1e、レビューの直し 後述）

`ReviewGit`（clone で共有、serve ではルートと自動マージが同じもの）が `KeptReads` を持つ: (repository, head, 先端) → 変わったパスと範囲、
(repository, 先端) → CODEOWNERS。git の答え（期限切れ・予算切れ・git の失敗・`path_too_long` は持たない）だけを、上限（512 組・16 先端・
1 つの答えは 64 件と 8 KiB まで）の中で古いものから捨てて持つ。miss は今まで通り読む。DB の半分（押した人・owner の解決・selector）は毎回読む。
マージのジョブとキューの判定は今まで通り毎回新しい `ReviewGit`（持った答えを使わない）。

### 20.3 A/B（A = `main`、B = ブランチ。A/A の後に深さ 1 の ABBA、深さ 2 の ABBA）

| 回（順） | 版・深さ | `span_s` | `drain.per_min` | 最後の作成（s） | 起動 / MR | serve / worker | serve `ls-tree` / `diff-tree` / `rev-list` / `merge-tree` | `FG-DOC-0009` の作り直し |
|---|---|---|---|---|---|---|---|---|
| aa1 | A・1 | 132.5 | 218.8 | 25.3 | 44.27 | 21.3 / 23.0 | 6.21 / 5.15 / 4.34 / 1.79 | 1 |
| aa2 | A・1 | 218.9 | 134.0 | 40.3 | 45.25 | 21.0 / 24.2 | 6.05 / 4.97 / 4.14 / 1.88 | 1 |
| m1 | A・1 | 162.5 | 174.3 | 25.1 | 44.20 | 21.2 / 23.0 | 6.15 / 5.08 / 4.23 / 1.84 | 0 |
| b1 | B・1 | 159.0 | 188.2 | 31.8 | **35.13** | 12.3 / 22.9 | 2.33 / 2.38 / 1.55 / 2.14 | 0 |
| b2 | B・1 | 123.7 | 226.8 | 18.1 | **33.90** | 12.2 / 21.8 | 2.32 / 2.37 / 1.54 / 2.18 | 0 |
| m2※ | A・1 | 307.7 | 146.2 | 146.4 | 48.81 | 22.3 / 26.6 | 6.47 / 4.56 / 3.72 / 1.90 | 429（6 本は断り） |
| m2r | A・1 | 131.0 | 212.7 | 20.4 | 44.64 | 21.8 / 22.8 | 6.38 / 5.30 / 4.54 / 1.85 | 0 |
| dm1 | A・2 | 161.9 | 172.2 | 22.9 | 44.46 | 21.5 / 23.0 | 6.26 / 5.19 / 4.34 / 1.85 | 0 |
| db1 | B・2 | 123.5 | 228.0 | 20.1 | **34.75** | 12.4 / 22.4 | 2.33 / 2.40 / 1.57 / 2.20 | 0 |
| db2 | B・2 | 149.4 | 178.6 | 17.4 | **35.26** | 12.5 / 22.8 | 2.37 / 2.45 / 1.64 / 2.21 | 0 |
| dm2 | A・2 | 130.3 | 249.1 | 34.2 | 44.22 | 21.2 / 23.0 | 6.23 / 5.10 / 4.26 / 1.71 | 56 |

※ m2 は機械の遅い回: 最後の作成が 146 s（ほかは 17〜40 s）、作成の確かめが負荷で時間切れの `FG-DOC-0009` の作り直しが 429 回、
6 本は作り直しの上限で 503（何も作らずに断る正しい形）、394/400 で `verdict` NG、`integrity` は ok。比べる組から外し、同じ版の
m2r を続けて測った。ほかの 10 回は 400/400、`verdict`・`integrity` ok、`summary.error_codes` は空。

| 組 | `span_s` A / B（s） | 組ごとの差 B − A | 起動 / MR A / B |
|---|---|---|---|
| A/A（aa1 → aa2） | 132.5 → 218.9 | +86.4 | 44.3 → 45.3 |
| 深さ 1（m1 b1 b2 m2r） | 146.8 / 141.4 | −3.5（A が先）・−7.3（B が先） | 44.4 / 34.5 |
| 深さ 2（dm1 db1 db2 dm2） | 146.1 / 136.5 | −38.4（A が先）・+19.1（B が先） | 44.3 / 35.0 |

- **起動は減った**: B の 4 回（33.9〜35.3）は A の 6 回（44.2〜45.3）より全部少ない（平均 −9.8、−22 %）。減ったのは serve の
  `ls-tree`（CODEOWNERS、6.2 → 2.3）・`diff-tree`（5.1 → 2.4）・`rev-list`（4.3 → 1.6）。`merge-tree` は 1.8 → 2.2 と少し増えた
  （最初の判定で merge result がまだ無い割合が上がった形。数は小さい）。worker は変えていない（A 22.8〜24.2、B 21.8〜22.9）。
- **`span_s` は揺れの中**: A/A の差（86 s）が組の差（−38〜+19 s）よりずっと大きい。B の平均は A より 5〜10 s 短いが、見分けられない。
  `FG-DOC-0009` の作り直しは A の 4 回（1・1・429・56）、B は 0。

### 20.4 レビュー（git-protocol、差分だけ渡した）

CRITICAL・HIGH なし。キーは読みの入力をすべて覆う（上限は定数、merge result の近道と試しのマージは同じ答え、`GIT_NO_REPLACE_OBJECTS=1`）、
失敗は持たない、承認の閉じた側は保つ、権限の後に読む・利用者の情報は持たない、await を跨いでロックを持たない、と確かめられた。
MEDIUM 2: (1) 上限が件数だけで最悪 512 MiB → 1 つの答え 64 件・パスの和 8 KiB・先端 16 に下げた（最悪 約 6 MiB + 1 MiB）。
(2) 試験が「同じ先端の新しい head」と「失敗は持たない」を実 git で見ていない → 実 git の試験に新しい head の段（パスと範囲だけ
読み直し、CODEOWNERS は持ったもの）を足した。失敗は単体の試験（`kept_tests`）で見る。LOW 3（同時の miss は両方読む・持った答えは
object より長く生きる・FIFO で数えの info が無い）は ADR の既知の限界に書いた。**A/B のバイナリはこの直しの前（308cfb1e）**:
直しは上限だけで、文書の MR（パス 1・範囲 1 コミット）の動きは同じ。

### 20.5 次の手

- serve の残り 12.3 / MR: MR の作成 4.25（`ls-tree` 2・`cat-file` 1・`merge-base` 1）、列車の段 3.9（うち 2 は列車を作る仕事）、
  自動マージの判定の miss（先端ごと・head ごとの最初の 1 回、約 4）。worker の prepare 15 / MR が最大の残り。
- Linux（本番の形）で同じ A/B。この機械の A/A の揺れ（65 %）では起動の −22 % が速さに出ても見分けられない。

片づけ: serve と worker は記録した PID だけを止めた（`s14-run.sh` の中）。今回の DB（`forge_s14_*` 12 個）と `D:/APP/gs-ab-env-s14/<TAG>` は
各回の終わりに消した。`D:/APP/gs-target-s14` は最後に消す（worktree `D:/APP/GitStation-wt-s14` はブランチのため残す）。結果（JSON・JSONL・
serve / worker のログ・jobs の CSV）はリポジトリに入れていない（作業のスクラッチ `ab-results` の `s14-*`・`a-burst-s14*`・`serve-s14*`・
`worker-s14*` だけ）。測定用の名札の差分はスクラッチ `s14-profile.diff`、数えの道具は `s14-sites.js`（コミットしない）。

## 21. prepare と MR の作成の起動を減らす（ブランチ `perf/git-prepare-create-spawns`、2026-11-30）

**結論**: prepare と作成の起動を 1 本ずつ引数と呼び手で数え、同じ答えの読みを長く生きる `cat-file` と object id のキーの答えに置き換えた
（ADR-0037 の追記 j、コード f07bf021・レビューの直し 73285f32）。**MR あたりの起動 35.1 → 25.1（−28 %、4 回とも `main` の 6 回すべてより
少ない）**、prepare 15 → 10、作成 4.25 → 約 1.3、衝突の予測 3.2 → 1.9。`span_s` は 4 組中 3 組でブランチが短く（平均 164.0 → 116.1 s）、
残る 1 組は A/A の差の中。マイグレーション・設定キー・エラーコードは無い。**入れてよい。**

**条件**: §20 と同じ（`a-burst` 400 本、文書、レーン on、mergeability の束ね 1000 ms、列車の窓 2000 ms、1 回ごとに新しい DB と保存先、
回の間 10 s、`RUST_LOG=info,forge_db=debug,forge_git::spawn=debug`）。待ち受け 127.0.0.1:39511、DB `forge_s15_<TAG>`。
バイナリは `CARGO_TARGET_DIR=D:/APP/gs-target-s15` の release を版ごとに写して md5 で分けた（main `99a6906b`（29fa2786、別の
detached worktree で作った）、測定用 `d97404d1`（73285f32 + 名札、コミットしない）、ブランチ `e4ea5a11`（73285f32）。ブランチだけが
文字列 `diff_remembered` を持つ）。数えは「最初の作成→最後のマージ」の窓の中の `forge.git.spawn`（serve + worker）。

注意（道具）: 2 つの worktree が 1 つの `CARGO_TARGET_DIR` を分けると、ソースを編集しながら作った release が「新しい」と見なされ、
`target/release/forge.exe` が別の worktree のもののまま残ることがあった（1 回目の B の md5 が main と同じ）。変えたファイルを `touch` して
作り直し、md5 と固有の文字列で確かめた。

### 21.1 どこで起動していたか（実 git の試験、同じ先端の 2 本目の文書の MR、パスの集合 on）

測定用に起動 1 本ずつへ引数と forge の関数の呼び手（backtrace の forge のフレーム）を載せた（コミットしない、スクラッチ `s15-prof-args.diff`）。
`main` の 2 本目: prepare 15（refresh: `for-each-ref`・`update-ref`・`merge-base` / mergeability: `merge-tree`・`diff-tree` 2・`ls-tree`
（`.forge-ci.yml`）・`commit-tree`・`for-each-ref`（merge ref）・`update-ref` / checks: `diff-tree`（risk）・`ls-tree`（head の木の全体）・
`cat-file --batch`（spec の索引）・`grep`・`cat-file --batch`（文書の改訂））と衝突の予測 3（`for-each-ref`・`diff-tree` 2）。
作成（HTTP）は `ls-tree` 2（型の有無・head の木の全体）・`cat-file --batch` 1・`merge-base` 1。直したのは同じ答えの読み 5 種（ADR-0037 追記 j）。

### 21.2 測定用の版（p1、深さ 1、span 175.2 s、400/400）

| 呼び手 | 起動 / MR | 前（§19・§20） |
|---|---|---|
| prepare（refresh / mergeability / checks） | **10.0**（3.0 / 5.0 / 2.0） | 15（3 / 7 / 5） |
| HTTP（作成と push） | **1.32**（`merge-base` 1.0・`for-each-ref` 0.23・`receive-pack` 0.04） | 4.3 |
| 衝突の予測（`conflict_scan`） | **1.88**（`for-each-ref` 0.66・`merge-base` 0.61・`diff-tree` 0.60） | 3.2 |
| 確かめ直しの mergeability | 3.59（`ls-tree` 0、`for-each-ref` 1.03・`merge-tree` 0.53・`diff-tree` 0.53 ほか） | 5.1 |
| serve の自動マージの判定（名札なし） | 4.84 | 約 4 |
| キューの列車の段（`q.*`） | 3.9 | 3.9 |
| 合計（serve 9.11 + worker 16.37） | **25.48** | 34.8 |

### 21.3 A/B（A = `main`、B = ブランチ。A/A の後に深さ 1 の ABBA、深さ 2 の ABBA）

| 回（順） | 版・深さ | `span_s` | `drain.per_min` | 最後の作成（s） | 起動 / MR | serve / worker | prepare p50（ms） | 作成 p50（ms） | `FG-DOC-0009` の作り直し |
|---|---|---|---|---|---|---|---|---|---|
| aa1 | A・1 | 125.9 | 216.7 | 17.4 | 35.06 | 12.29 / 22.78 | 862 | 1255 | 0 |
| aa2 | A・1 | 137.3 | 207.3 | 23.9 | 34.75 | 12.16 / 22.59 | 1061 | 1803 | 0 |
| m1 | A・1 | 227.9 | 129.6 | 43.1 | 35.99 | 12.55 / 23.45 | 1449 | 3450 | 0 |
| b1 | B・1 | 96.7 | 284.5 | 15.7 | **25.36** | 8.98 / 16.38 | 675 | 1089 | 0 |
| b2 | B・1 | 132.2 | 203.4 | 21.0 | **24.97** | 9.12 / 15.86 | 883 | 1580 | 4 |
| m2 | A・1 | 163.8 | 176.3 | 28.0 | 34.82 | 12.32 / 22.49 | 1218 | 2323 | 0 |
| dm1 | A・2 | 126.9 | 250.3 | 31.2 | 34.27 | 12.31 / 21.95 | 822 | 1113 | 64 |
| db1 | B・2 | 135.8 | 193.8 | 20.6 | **25.41** | 9.09 / 16.32 | 911 | 1571 | 0 |
| db2 | B・2 | 99.5 | 277.0 | 19.2 | **24.76** | 8.93 / 15.83 | 754 | 1480 | 0 |
| dm2 | A・2 | 202.4 | 161.7 | 54.3 | 35.64 | 12.42 / 23.22 | 1111 | 3870 | 20 |

全 11 回（p1 を含む）400/400、`verdict`・`integrity` ok、`summary.error_codes` は空、作成のあきらめ 0。

| 組 | `span_s` A / B（s） | 組ごとの差 B − A | 起動 / MR A / B |
|---|---|---|---|
| A/A（aa1 → aa2） | 125.9 → 137.3 | +11.4 | 35.1 → 34.8 |
| 深さ 1（m1 b1 b2 m2） | 195.9 / 114.5 | −131.2（A が先）・−31.6（B が先） | 35.4 / 25.2 |
| 深さ 2（dm1 db1 db2 dm2） | 164.7 / 117.7 | +8.9（A が先）・−102.9（B が先） | 35.0 / 25.1 |

- **起動は減った**: B の 4 回（24.8〜25.4）は A の 6 回（34.3〜36.0）より全部少ない（平均 −10.0、−28 %）。serve 12.3 → 9.0（作成の
  `ls-tree`・`cat-file`。serve の `ls-tree` 2.3 → 0.2 / MR）、worker 22.7 → 16.1（prepare と衝突の予測と確かめ直し）。
- **prepare 1 回は短い**: p50 の平均 1087 → 806 ms（−26 %）。作成の p50 も A の遅い 2 回（m1 3.5 s・dm2 3.9 s）のようには延びない。
- **`span_s`**: 3 組で B が短く、1 組は +8.9 s（A/A の差の中）。平均 164.0 → 116.1 s。A の遅い回（m1・dm2）は最後の作成が 43・54 s で、
  作成の重さが効いている形。§20 の A/A（86 s）を思えば差の大きさは言い切れない。

### 21.4 レビュー（git-protocol、差分だけ渡した）

CRITICAL・HIGH なし。答えの同じさ（`ls-tree` の順・正準のモード・submodule の `-`・`%7s`）、diff のキー（object id だけ、
`GIT_NO_REPLACE_OBJECTS=1`）・上限・切れ方、merge ref の CAS（古い値は git が断り、読んでから書く）、`forget_but` が sync の書かない ref だけを
残す、すべてのやり取りに期限・引数のベクトル・検証した id、読めない木を「無い」と答えない、と確かめられた。
MEDIUM 1: 木の大きいリポジトリでは `blobs_under` のたびに最大 128 の木を読んでから `ls-tree` に戻る → そのリポジトリを 10 分の間は歩かない
（直した、試験に足した）。LOW 3: merge ref の 3 回の git が別々の期限 → 1 つの期限に（直した）。プローブのブラウザがハンドラーごと → 小さな
プール（8 リポジトリ・4 MiB）に（直した、共有はしていない）。復元した後の diff の答え → ADR の既知の限界（今まで通り）。
**A/B のバイナリはこの直しの後（73285f32）**。

### 21.5 次の手

- 残り 25 / MR のうち大きいもの: prepare 10（`diff-tree` 3・`update-ref` 2 ほか、どれも違う問い）、serve の自動マージの判定 4.8（追記 i の miss）・
  キューの列車 3.9（2 は列車を作る仕事）、確かめ直しの mergeability 3.6（着地ごとの target の移動で新しい組）。
- Linux（本番の形）で同じ A/B。この機械の A/A の揺れでは速さの差の大きさを言い切れない。

片づけ: serve と worker は記録した PID だけを止めた（`s15-run.sh` の中）。今回の DB（`forge_s15_*` 11 個）と `D:/APP/gs-ab-env-s15/<TAG>` は各回の
終わりに消した。main を作った detached worktree `D:/APP/GitStation-wt-s15-main` は消した。`D:/APP/gs-target-s15` は最後に消す（worktree
`D:/APP/GitStation-wt-s15` はブランチのため残す）。結果（JSON・JSONL・serve / worker のログ・jobs の CSV）はリポジトリに入れていない（作業の
スクラッチ `ab-results` の `s15-*`・`a-burst-s15*`・`serve-s15*`・`worker-s15*` だけ）。測定用の差分はスクラッチ `s15-prof-args.diff`（引数と呼び手）、
`s14-profile.diff` + `s15_prof_worker.py`（名札）。どれもコミットしない。

## 22. 変わったパスの diff と承認の範囲の起動を減らす（ブランチ `perf/git-prepare-automerge-spawns`、2026-11-30）

**結論**: S15 の後の残り（worker の prepare 約 10・serve の自動マージの判定 約 4.8 / MR）を名札と引数で数え直し、同じ答えの読み 2 種を
置き換えた（ADR-0037 の追記 k、コード 9fd0dfc6・43c71f54・b56bcbb7）: (1) `diff-tree --no-renames -r -z --raw` を長く生きる `cat-file` で
2 つの木から作る（git と同じバイト列、取っておく diff に入れる）、(2) 承認の範囲（`rev-list`）を target の先端の鎖から答える。
**MR あたりの起動 25.0 → 19.4（−23 %、4 回とも `main` の 5 回すべてより少ない）**、serve 9.0 → 6.6、worker 16.0 → 12.7。
`span_s` は 4 組中 3 組でブランチが短い（揺れは大きい）。マイグレーション・設定キー・エラーコードは無い。**入れてよい。**

**条件**: §21 と同じ（`a-burst` 400 本、文書、レーン on、mergeability の束ね 1000 ms、列車の窓 2000 ms、1 回ごとに新しい DB と保存先、
回の間 10 s、`RUST_LOG=info,forge_db=debug,forge_git::spawn=debug`）。待ち受け 127.0.0.1:39521、DB `forge_s16_<TAG>`。
バイナリは worktree ごとに別の `CARGO_TARGET_DIR` で作った（main: detached worktree `D:/APP/GitStation-wt-s16-main`・
`D:/APP/gs-target-s16-main` → md5 `7d4f93fd`、637ab16b。ブランチ: `D:/APP/gs-target-s16` → `710714ee`、b56bcbb7。測定用 `644d9b91`
（b56bcbb7 + 名札、コミットしない））。ブランチだけが文字列 `forge.git.diff_walked`・`forge.review.range_carried` を持つ。
この日は機械が混んでいて、`run-all.sh` が共有のロックを数時間待った回がある（待ちの間は serve と worker は空回り、測定はロックの後）。

### 22.1 どこで起動していたか（S15 の測定用の版 p1 の名札）

| 呼び手 | 起動 / MR | うち置き換えたもの |
|---|---|---|
| prepare（refresh 3・mergeability 5・checks 2） | 10.0 | mergeability の `diff-tree` 2（(merge base, head) と (先端, 試しのマージの木) の `--raw`） |
| 確かめ直しの mergeability | 3.6 | `diff-tree` 0.53 |
| 衝突の予測 | 1.9 | `diff-tree` 0.60（相手の側と target の差） |
| serve の自動マージの判定（名札なし） | 4.84 | `rev-list` 2.22（承認の範囲）・`diff-tree` 1.20（merge result の変わったパス） |

`diff-tree --raw` は 2 つの木の object で決まる。範囲は target が前へ進んだだけなら前の先端の範囲から決まり、親 1 つの head なら
親が target にあるかで決まる。risk の `diff-tree -M --numstat`（行数が要る）と spec の `grep` は置き換えていない。

1 回目の範囲の試み（(head, 前の先端) ごとに `rev-list 新 ^前` を 1 回）は、測定用の版で serve の `rev-list` が 2.22 → 2.09 にしか
減らなかった（判定する先端が MR ごとに違い、移動を分け合えない）。先端の鎖（新しい先端ごとに 1 回）と親からの範囲に作り直した。

### 22.2 測定用の版（p1、深さ 1、span 130.1 s、400/400）

| 呼び手 | 起動 / MR | 前（§21.2） |
|---|---|---|
| serve 全体 | **6.54**（自動マージの判定 2.49: `merge-tree` 1.13・`rev-list` 1.08（window の外を含む。window 内 0.37）） | 9.11 |
| worker 全体 | 15.83（prepare 8.5・確かめ直し 4.0・衝突の予測 2.1・名札なし `for-each-ref` 1.3） | 16.37 |
| worker の `diff-tree` | 1.0（prepare の risk だけ） | 3.1 |
| 合計 | **22.37** | 25.48 |

worker は確かめ直しの回数（着地ごとの target の移動）が回ごとに揺れ、`merge-tree`・`commit-tree`・`update-ref` が少し多い回だった。

### 22.3 A/B（A = `main`、B = ブランチ。A/A の後に深さ 1 の ABBA、深さ 2 の ABBA）

| 回（順） | 版・深さ | `span_s` | `drain.per_min` | 最後の作成（s） | 起動 / MR | serve / worker | serve `diff-tree` / `rev-list` | prepare p50（ms） | 作成 p50（ms） | `FG-DOC-0009` の作り直し |
|---|---|---|---|---|---|---|---|---|---|---|
| aa0※1 | A・1 | 139.9 | 186.5 | 22.2 | 25.40 | 9.01 / 16.40 | 2.39 / 1.50 | — | 1532 | 0 |
| aa1 | A・1 | 125.8 | 211.4 | 21.1 | 25.81 | 9.01 / 16.80 | 2.39 / 1.57 | — | 1640 | 0 |
| aa2※2 | A・1 | 481.0 | 53.2 | 31.0 | 48.93 | 9.73 / 39.20 | 2.56 / 1.77 | — | 2073 | 13 |
| m1 | A・1 | 124.9 | 216.3 | 22.3 | 25.61 | 8.92 / 16.68 | 2.37 / 1.53 | 865 | 1670 | 6 |
| b1 | B・1 | 94.9 | 300.2 | 25.8 | **19.66** | 6.36 / 13.30 | 1.14 / 0.29 | 604 | 1541 | 5 |
| b2 | B・1 | 91.1 | 299.7 | 20.6 | **19.25** | 6.52 / 12.73 | 1.16 / 0.39 | 575 | 1558 | 4 |
| m2 | A・1 | 163.6 | 166.0 | 27.0 | 24.86 | 9.47 / 15.39 | 2.50 / 1.65 | 707 | 1911 | 33 |
| dm1 | A・2 | 106.0 | 244.1 | 17.3 | 24.46 | 8.95 / 15.51 | 2.41 / 1.48 | 638 | 1324 | 0 |
| db1 | B・2 | 127.6 | 206.0 | 22.7 | **19.48** | 6.90 / 12.58 | 1.18 / 0.44 | 653 | 1584 | 10 |
| db2 | B・2 | 122.8 | 232.5 | 25.0 | **19.05** | 6.76 / 12.29 | 1.19 / 0.38 | 587 | 1252 | 40 |
| dm2 | A・2 | 95.7 | 307.5 | 20.6 | 24.19 | 8.94 / 15.25 | 2.37 / 1.57 | 670 | 1297 | 0 |

※1 aa0 は 1 回目の試みの間に走った同じ `main` の回（参考）。※2 aa2 は機械の遅い回（作成→投入 p50 107 s、worker の起動 39 / MR。
確かめ直しが積み上がった形）。比べる組から外した。全 12 回（p1 を含む）400/400、`verdict`・`integrity` ok、`summary.error_codes` は空、
作成のあきらめ 0。

| 組 | `span_s` A / B（s） | 組ごとの差 B − A | `drain.per_min` A / B | 起動 / MR A / B |
|---|---|---|---|---|
| A/A（aa1 → aa2） | 125.8 → 481.0 | +355（遅い回） | 211.4 → 53.2 | 25.8 → 48.9 |
| 深さ 1（m1 b1 b2 m2） | 144.3 / 93.0 | −30.0（A が先）・−72.5（B が先） | 191.2 / 300.0 | 25.2 / 19.5 |
| 深さ 2（dm1 db1 db2 dm2） | 100.9 / 125.2 | +21.6（A が先）・−27.1（B が先） | 275.8 / 219.3 | 24.3 / 19.3 |

- **起動は減った**: B の 4 回（19.05〜19.66）は A の 5 回（24.19〜25.81、aa2 を除く）より全部少ない（平均 −5.7、−23 %）。serve 9.0 → 6.6
  （`diff-tree` 2.4 → 1.2 は q.risk だけ残る、`rev-list` 1.6 → 0.4）、worker 16.0 → 12.7（`diff-tree` は risk だけ）。
- **prepare 1 回は短い**: p50 の平均 720 → 605 ms（−16 %）。
- **速さ**: 4 組中 3 組で B が短い。深さ 1 では B の 2 回とも 300/分、深さ 2 は A の dm2 が 307/分と速く、平均は A が上。400/分の目標には
  どちらも届かない（最高 307.5/分）。この機械の揺れ（A/A の差）では大きさは言い切れない。

### 22.4 レビュー（git-protocol、差分だけ渡した、2 回）

1 回目（9fd0dfc6）: CRITICAL・HIGH なし。`tree-diff.c` との同じさ（`base_name_compare`、file↔dir は D の後に A、`S_IFMT` の T、正準の
モード、ゼロの id、submodule と順でない木と tag と SHA-1/256 の混在は答えない、memo のキーのパス、replace ref は無効）と範囲の集合の
議論が確かめられた。MEDIUM 2: prime が止まると呼び手の timeout をもう 1 回使う → prime は 1/4（最大 2 s）、承認の読みは評価の残りで
切る（直した）；移動の読みが範囲の時間を食う → 残りの 1/3 まで（直した）。LOW: 答えない理由の debug（`forge.git.diff_unwalked`、直した）、
木 256 の上限まで読んでから git に戻る・serve に別のブラウザ（ADR の既知の限界）。
2 回目（43c71f54、先端の鎖）: CRITICAL・HIGH なし。(a) 持った範囲の持ち越し・(b) 親 1 つの head の範囲の数学、merge commit と
root の head は答えない、head が先端の場合、SHA-256 が確かめられた。MEDIUM 3: 遅れて来た古い先端で鎖を作り直す → 同じ先端が
2 回続けて断られたときだけ；同じ新しい先端を同時に読んだ評価が範囲を git で読み直す → 足されていれば持ち越す；使う先の無い鎖の
読み → 持った範囲もブラウザも無ければ読まない（3 つとも直した、b56bcbb7）。LOW: 最初の鎖を同時に作って上書き（直した）、木の id の
検証（直した）、日付の狂いで git の答えの方が大きくなる場合（ADR の既知の限界）。**A/B のバイナリはこの直しの後（b56bcbb7）**。

途中で見つけた不具合（コミット前、試験で見つけた）: `if let Some(..) = self.kept().latest_range(..)` の一時的なガードが if-let の間
生き、中でもう 1 回 `kept()` を取ってデッドロックした（実 git の試験が 360 s を超えて止まった）。束縛してから if-let にした。
ゲートの nextest で `forge-review::merge_queue_git queue_paths::a_direct_merge_of_a_carried_mr_asks_for_its_merge_result_at_once` が
Windows のテストのスレッドのスタックあふれ（0xc00000fd、単独でも再現、`main` では通る）。mistake-memory `mk-20261129-4f2dfd` の通り、
`ReviewGit::reads` の呼び出しと新しい読み（prime・範囲の持ち越し）を `Box::pin` にして直した（答えは変わらない。A/B のバイナリはこの直しの前）。

### 22.5 次の手

- 残り 19.4 / MR のうち大きいもの（測定用の版）: worker の prepare 8.5（refresh の `for-each-ref`・`update-ref`・`merge-base`、
  mergeability の `merge-tree`・`commit-tree`・`update-ref`、risk の `diff-tree -M --numstat`、spec の `grep`）、確かめ直しの mergeability
  4.0（target の先端の `for-each-ref` 1.4）、衝突の予測 2.1、名札なしの worker の `for-each-ref` 1.3、serve のキューの列車 3.9。
  ref の読み（`for-each-ref` 合計 約 4 / MR）が次の候補。
- Linux（本番の形）で同じ A/B。

片づけ: serve と worker は記録した PID だけを止めた（`s16-run.sh` の中）。今回の DB（`forge_s16_*` 12 個）と `D:/APP/gs-ab-env-s16/<TAG>` は
各回の終わりに消した。試験の途中で止めた 2 本の実 git の試験が残した DB 2 個も消した。main を作った detached worktree
`D:/APP/GitStation-wt-s16-main` と `D:/APP/gs-target-s16-main`・`D:/APP/gs-target-s16` は最後に消す（worktree `D:/APP/GitStation-wt-s16` は
ブランチのため残す）。結果（JSON・JSONL・serve / worker のログ・jobs の CSV）はリポジトリに入れていない（作業のスクラッチ `ab-results` の
`s16-*`・`a-burst-s16*`・`serve-s16*`・`worker-s16*` だけ）。測定用の差分は §21 と同じ `s14-profile.diff` + `s15_prof_worker.py`（コミットしない）。

## 23. ref の読みを減らす試み（ブランチ `perf/git-ref-read-spawns` 9b938b34、2026-11-30）: 入れない（得が約 10 % に届かない）

**変えたこと**（コードは 9b938b34、ブランチに残し `main` には入れない）: (1) worker の mergeability の掃除（`verify_decided`）が
バッチの target の先端を 1 行ずつ `for-each-ref` で読んでいたのを、リポジトリごとに 1 回の `read_named_refs` に、(2) prepare の
スナップショットの無い mergeability のジョブが、target の先端と merge ref を別々に読んでいたのを 1 回の `read_ref_snapshot` に
（merge ref の値は CAS の古い値。git が確かめ、古ければ読み直す）。実 git の試験（掃除 2 行で起動 1、確かめ直し 6 → 5）は通った。
git-protocol のレビューは CRITICAL・HIGH なし（LOW 3: スナップショットの読みが期限切れなら先端の読みでもう 1 回待つ・失敗の
試験が無い・ジョブの中の古い merge ref の試験が無い）。

**測定**（§22 と同じ条件、待ち受け 127.0.0.1:39531、DB `forge_s17_<TAG>`。A = `main` 9e38d97d（md5 `84c3e1f6`）、B = 9b938b34
（md5 `199fa2c8`）。名札つきの版は rustc の `STATUS_ACCESS_VIOLATION` でビルドに失敗し、p1 は無い）:

| 回（順） | 版・深さ | `span_s` | `drain.per_min` | 起動 / MR | serve / worker | worker の `for-each-ref` / MR | `FG-DOC-0009` の作り直し |
|---|---|---|---|---|---|---|---|
| aa1 | A・1 | 92.3 | 306.7 | 19.95 | 6.46 / 13.49 | — | 0 |
| aa2 | A・1 | 156.0 | 167.8 | 21.45 | 6.74 / 14.70 | — | 18 |
| m1 | A・1 | 92.4 | 301.8 | 19.52 | 6.56 / 12.96 | 3.38 | 3 |
| b1 | B・1 | 123.3 | 228.6 | 19.29 | 6.67 / 12.62 | 2.59 | 28 |
| b2 | B・1 | 115.1 | 230.1 | 18.11 | 6.58 / 11.53 | 2.42 | 2 |

全 5 回 400/400、`verdict`・`integrity` ok、エラーコード 0、作成のあきらめ 0。

- 起動は A 平均 20.3（19.5〜21.5）→ B 18.7（18.1〜19.3）、**−8 %**（A の一番少ない m1 からは −1〜−7 %）。worker の `for-each-ref` は
  約 −0.9 / MR だけで、残りの起動は確かめ直しの回数（着地ごとの target の移動）の揺れの方が大きい。
- `span_s` は m1 92.4 → b1 123.3・b2 115.1 と B が遅い組だけ（揺れの中と読むが、良くなる証拠は無い）。
- 指示の「最初の測定で起動の得が約 10 % に届かなければ止める」に当たるので、ABBA の残り・深さ 2・ゲートの全体は走らせずに止めた。

**次の手**: 残りの起動の大きなものは確かめ直しの mergeability（着地ごとに `merge-base`・`merge-tree`・`commit-tree`・`update-ref`）と
prepare の `merge-tree`・`commit-tree`・`update-ref`（どれも新しい答えを作る仕事）。起動の数ではなく、着地あたりの確かめ直しの数を
減らす（列車の着地で動いた target に対し、待つ MR の merge result をまとめて作る）か、Linux で測る段階。

片づけ: 各回の DB と `D:/APP/gs-ab-env-s17/<TAG>` は各回の終わりに消した。`D:/APP/GitStation-wt-s17-main`・`D:/APP/gs-target-s17`・
`D:/APP/gs-target-s17-main` は消した。結果はスクラッチ `ab-results` の `s17-*` だけ。
