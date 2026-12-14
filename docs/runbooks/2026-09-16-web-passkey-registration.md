# runbook: web endpoint に passkey を登録する

web gateway (`hyoui web`) の `/api/*` と WebSocket attach は、**登録済みの端末でしか開けない** ([DR-0036](../decisions/DR-0036-passkey-auth-for-web-endpoints.md))。`auth = "none"` は設けていないので (DR-0036 決定 9)、**登録を 1 本も持たない endpoint はブラウザから開けない**。この手順で、ブラウザから開く endpoint ごとに端末を登録する。以下の「決定 N」は DR-0036 の決定を指す。

登録はホスト上の CLI に閉じている (決定 2)。リモートからの登録経路も復旧経路も無いので、**端末を全部失うと `hyoui web passkey add` を打ち直すところからやり直す** (= ホストに入れれば必ず復旧できる、という形にしてある)。

## 前提

- **endpoint が https である。** `Secure` cookie が保存されない平文 http ではリロードごとに passkey を求められ、そもそも WebAuthn 自体が走らない (DR-0036 の前提条件表)。gateway 自身は TLS を終端しないので、前段の reverse proxy に TLS を終端させる
- **手元で https を立てずに試す時は `http://localhost:<port>/` で開く (未検証)。** `hyoui web passkey add` は `http` の endpoint も受け付け、`--endpoint http://localhost:<port>/` で登録する (`<port>` は unit の `listen` の port)。`http://localhost` はブラウザが secure context と扱うので WebAuthn が走る見込みだが、この形でのブラウザでの登録と、refresh cookie (`Secure` 属性付き) が保存されてリロードを越える往復は確かめていない。`http://127.0.0.1:<port>/` は別物で、使わない: endpoint は文字列で照合するので `localhost` で登録した credential は `127.0.0.1` では引けず、さらに WebAuthn の仕様では RP ID は domain で、IP address を RP ID にできない (gateway は host 部分をそのまま RP ID にするので、`127.0.0.1` の endpoint では RP ID が IP address になる)
- **ブラウザから開く URL が決まっている。** endpoint は前段の reverse proxy が公開する URL である。複数の unit (例えば stable と unstable) を前段で 1 つの名前に束ねて片方が落ちたらもう片方に回す構成 ([DR-0034](../decisions/DR-0034-service-multi-unit-and-stable-unstable-ha.md) 決定 8) では、束ねた endpoint (`https://hyoui.<host>.example.jp`) と、unit ごとに直接開く endpoint (`https://hyoui-stable.<host>.example.jp` / `https://hyoui-unstable.<host>.example.jp`) がそれぞれ別の endpoint になる
- **登録は endpoint ごと** (決定 3)。束ねた endpoint の 1 本で日常の閲覧は足り、unit ごとの endpoint の登録は、その unit を狙って開く時だけ要る
- `hyoui web passkey --help` が出る版であること。**gateway が動いていなくてもよい** (CLI が state file を直に書く、決定 2)

## 手順

### 1. endpoint に 1 本登録する

ホスト上で打つ:

```bash
hyoui web passkey add --endpoint https://hyoui.<host>.example.jp --label "MacBook"
```

出るのは **招待 URL と 6 桁コード**の 2 つ。

```json
{
  "endpoint": "https://hyoui.<host>.example.jp/",
  "sub": "hyoui.<host>.example.jp-1",
  "invite_url": "https://hyoui.<host>.example.jp/#register=eyJ...",
  "code": "414510",
  "expires_at": "2026-09-16T12:30:48Z"
}
```

- URL の token は **fragment (`#`)** にあるので、server にも proxy log にも Referer にも乗らない。それでも他人に見せる経路 (チャット等) に貼らない
- **コードは URL に入っていない。** URL が漏れただけでは登録にならない設計なので、URL とコードを同じ経路で送らない (手元の端末なら画面を見ればよい)
- 有効期限は **10 分**。切れたら `add` を打ち直す (使われなかった登録は次の読み書きで掃除される)

### 2. 登録したい端末で URL を開く

**top-level で開く。** iframe の中では登録が走らない (決定 6 — 招待 URL は必ず新しいタブ / ブラウザで開く)。

1. Mac なら Safari か Chrome、iPhone なら Safari でその URL を開く
2. 登録ページが 6 桁コードの入力を求めるので、CLI に出た数字を入れる
3. 端末の生体認証 (Touch ID / Face ID) が走り、通ると **そのまま閲覧できる状態になる** (= 登録が即サインイン、決定 2)

コードを **5 回間違えるとその URL が焼ける**。焼けたら `add` を打ち直す (= 焼けたことと期限切れは区別せず、どちらも「登録 URL を再発行してください」)。

### 3. 登録を確認する

```bash
hyoui web passkey list
```

`endpoint` / `sub` / `device_label` / `registered_at` が出る。`backup_state` が `true` なら iCloud キーチェーン等で同期される passkey である (= 他の端末でも使える)。**これらは記憶の手がかりで、認証の判定には使っていない** (決定 3)。

```bash
hyoui web session list   # 認証セッション (token family)。PTY の session とは別物
```

### 4. ほかの endpoint も要るなら同じ手順を繰り返す

```bash
hyoui web passkey add --endpoint https://hyoui-unstable.<host>.example.jp --label "MacBook"
hyoui web passkey add --endpoint https://hyoui-stable.<host>.example.jp   --label "MacBook"
```

**束ねた endpoint の credential は unit ごとの endpoint では使えない** (origin が違う)。逆も同じ。endpoint を増やすたびに登録が 1 回増える。

### 5. 束ねた endpoint の切り替わりを確かめる (複数 unit を束ねている時)

束ねた endpoint に登録した 1 本で、裏の unit が入れ替わっても再認証を求められないことを見る (決定 4 — record は unit を跨いで同じ file から引ける)。

```bash
# 束ねた endpoint をブラウザで開いたまま、前段が先に回す unit を落とす
hyoui web daemon stop unstable
# 画面がもう片方の unit に回る。再認証を求められないこと / WS が張り直せること
hyoui web daemon start unstable
```

## 失効させる

```bash
hyoui web passkey remove <sub>      # 端末 1 台を失効 (credential + その session)
hyoui web session remove <id>       # ブラウザ 1 つの認証セッションだけ失効
```

どちらも **削除ではなく失効の記録** (tombstone) なので、`list` には「失効済み」として残る (= いつ何を消したかが後から読める)。

**効き方に段がある** (決定 4):

| 対象 | いつ効くか |
|---|---|
| 新しい認証 (`/auth/assert`) | 次の要求で即 |
| `/auth/refresh` | 次の要求で即 |
| 既に開いている WebSocket | **次の延長 (`auth.extend`) で切れる。最長 4 時間** |

「今すぐ全部切る」が要る時は unit を入れ替える:

```bash
hyoui web daemon restart --all   # WS は unit の再起動で必ず切れる
```

## 詰まった時の切り分け

| 症状 | 見るところ |
|---|---|
| ページは出るが操作できない / ログイン UI が出る | それは正常な 401 の表示。登録済みの端末で開いているか、`passkey list` にその endpoint の行があるか |
| 生体認証まで行くが「認証に失敗」 | **endpoint の文字列が違う可能性が高い。** `passkey list` の `endpoint` と、ブラウザの URL (`scheme://host[:port]/<path>/` の正規形) が 1 文字も違わないこと。`https://hyoui.<host>` と `https://hyoui.<host>/` は同じに扱われるが、host や path prefix が違えば別 endpoint = 別登録 |
| 生体認証が走らない | endpoint が https か (平文 http では WebAuthn 自体が走らない。`http://localhost` は例外として走る見込みだが未検証、`http://127.0.0.1` は RP ID が IP address になるので仕様上は使えない)。別のページの iframe に埋めて開いているなら、埋める側の iframe に `allow="publickey-credentials-get"` が要る。付いていなければ別タブで開く |
| リロードごとに passkey を求められる | refresh cookie が保存されていない。https であること、`Path` が endpoint の path と合っていること |
| コードが通らない | 5 回で URL が焼ける。`add` を打ち直す |
| `passkey add` が endpoint を拒否する | 正規化できない値 (query / fragment 付き、scheme 無し等)。完全な URL を渡す |

失敗の理由は応答では分けていない (決定 5 — 総当たりに手がかりを与えない)。切り分けは **unit の log** を読む (`hyoui web daemon log <name>`): そこには `authentication failed: <理由>` が出る。

## iframe に埋めて使う時の確認状況

別のページの iframe に埋めた endpoint での認証 (iframe 内の `navigator.credentials.get()` と、同一 site の iframe からの要求に `SameSite=Strict` の cookie が乗ること) は、Chrome で確認済み。Safari / iOS Safari は未検証で、特に iOS Safari の ITP が同一 site の iframe で `SameSite=Strict` の cookie を落とすかは分かっていない。落とす場合は iframe の中で refresh が効かず、リロードのたびに passkey を求められる。その時は別タブ (top-level) で開く。

## 関連

- [DR-0036](../decisions/DR-0036-passkey-auth-for-web-endpoints.md) — 認証の設計 (登録 / RP ID / cookie / 失効 / 無認証 mode を持たない判断)
- [DR-0034](../decisions/DR-0034-service-multi-unit-and-stable-unstable-ha.md) — 複数 unit を前段で束ねる構成、unit の管理
- [MANUAL の「ブラウザから操作する」](../MANUAL-ja.md#12-ブラウザから操作する-web) — gateway の unit を登録して起動する手順
