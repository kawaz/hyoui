# handshake cap 超過による reject 時の対処

> Status: Active
> Date: 2026-05-27
> Related: [DR-0008](../decisions/DR-0008-protocol-design.md) §2.2 (cap protocol)

## 症状

- client が daemon に `connect` した直後、handshake の段階で切断される
- daemon は `error` (code `protocol.malformed`) を返してから接続を閉じる。message は次のどれか:
  - `handshake.request.caps exceeds MAX_CAPS_COUNT`
  - `handshake.request.caps[*] exceeds MAX_CAP_LEN`
  - `handshake.request.token exceeds MAX_TOKEN_LEN`
- hyoui の CLI 同士では起きない。起きるのは、独自に実装した client が上限を超える `caps` や `token` を送った時

## 切り分け

1. handshake の上限 (`crates/hyoui/src/protocol/messages/handshake.rs`):
   | 定数 | 値 | 意味 |
   |------|----|----|
   | `MAX_CAPS_COUNT` | 32 | `caps` の要素数の上限 |
   | `MAX_CAP_LEN` | 64 byte | 1 つの cap string の byte 長の上限 |
   | `MAX_TOKEN_LEN` | 256 byte | token string の byte 長の上限 |
2. client が送った handshake がこれに収まるか:
   - 独自実装の場合: `caps.len() <= 32`、各 cap の `.len() <= 64`、`token.len() <= 256` を満たすか
   - hyoui の CLI が送る cap は `crates/hyoui/src/protocol/caps.rs` の `MVP_CAPS` (32 個より十分少ない) なので超えない
3. 送り手に心当たりが無い時は、socket に繋いだプロセスを探す (socket は同じ UID からしか開けない):
   ```bash
   lsof -U 2>/dev/null | grep '<id>.sock'
   ```

## 対処

1. **独自 client を直す**: 上限を超えていれば client 側で cap 数を絞る (使わない cap を送らない)
2. **token 形式を見直す**: hyoui の lock token は 128-bit の hex (32 byte)。`MAX_TOKEN_LEN = 256` を超える token は生成側の異常
3. **socket の権限を確かめる**: `<状態の root>/sessions/` は mode 0700。同じ UID 以外から繋げているなら権限が広がっている

## 予防

- 独自 client を実装する時は、`handshake.rs` の上限定数を見て送る前に同じ検査を入れる
- daemon の socket は同じ UID だけが開ける (`<状態の root>/sessions/` は 0700)。`chmod` で広げない
- handshake は認証の前に受ける。上限は、認証前の接続にメモリを抱え込ませないためにある

## 関連

- [DR-0008](../decisions/DR-0008-protocol-design.md) §2.2 — handshake message の schema、cap の dotted-name の仕様
- `crates/hyoui/src/protocol/messages/handshake.rs` — 上限定数の定義
- `crates/hyoui/src/daemon/accept.rs` の `validate_handshake_lengths` — 上限の検査と reject
