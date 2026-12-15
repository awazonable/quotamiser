# ADR-0014: 同期実行を既定にし、精算ラッチを日次で外せるようにする

- Status: Accepted
- Date: 2026-12-15

## Context

2026-12-15、音声 Bot の後回し処理（`background: true`）が二度問題を起こした。

- 17:03 の応答は `response.queued` から戻らず、6 分以上 Bot の音声ターンを止めた。
- 17:03 と 17:09 の応答は、retrieve で取得した応答に `usage` がなかった。精算（`invalid usage: Missing`）が `openai:small` を 2 件ラッチした（17:10、17:16）。

ラッチは日次ロールオーバでも再起動でも外れず、外す手段も無かった。立ったことはログにも出なかった。その結果、以後の呼び出しはすべて OpenRouter の無料モデルへ回り、運用者はそれに気づけなかった。

[ADR-0013](0013-client-requested-synchronous-dispatch.md) のヘッダは音声だけを同期にした。ユーザーは、background を既定から外すことを決めた。

## Decision

**既定の送信方法**

- `[safety] default_dispatch`（既定 `synchronous`）を設ける。既定では `max_output_tokens` の有無や大きさに関係なく、すべて同期（`background: false`）で送る。
- `threshold` にすると ADR-0010 の動作（`synchronous_max_output_tokens` 以下だけ同期）に戻る。
- `x-quotamiser-dispatch: background` を付けたリクエストは、既定に関係なく background で送り、cancel・retrieve 回収を使う。
- `x-quotamiser-dispatch: synchronous` は、既定が `synchronous` のときは何も変えない。`threshold` のときは ADR-0013 のとおり、明示上限があれば同期にする。
- それ以外の値は 400 にする。

**ラッチの手当て**

- `[safety] clear_latches_at_rollover`（既定 `true`）。日次ロールオーバで、精算が自動で立てるラッチ（理由が `invalid usage:` または `reported usage exceeded` で始まるもの）だけを外し、外した 1 件ごとにログへ 1 行出す。
- それ以外の理由のラッチは、ロールオーバでは外さない。これには、将来の課金検知による停止も含まれる。
- 精算でラッチが立ったとき、ログに 1 行出す。
- `GET /admin/status`（読み取り専用）で、当日の各 Pool の付与・消費・予約・残りと、有効なラッチの一覧を返す。認証は通常の API と同じである。
- `POST /admin/latches/clear` に `{"scope": "<scope>"}` または `{"all": true}` を送ると、ラッチを外す。
  - QuotaMiser と同じマシン（loopback）からの要求だけを受け付ける。LAN のトークンはクライアントと共有しているので、トークンだけでは外せない。
  - 外した件数をログに出す。

## Rationale

- 同期にすれば、`queued` で止まる経路と、retrieve で `usage` が欠ける経路を両方避けられる。
- 回収経路が要るクライアントは、ヘッダで選べる。
- 精算ラッチの目的は、見積もりや usage の不整合を人に知らせ、損失の連鎖を止めることである。理由を知らせずに無期限に OpenAI 経路を閉じるのは、その目的を超えている。
- 日次で外れても、1 日に失う量は、その日の付与の範囲に収まる。
- 課金の連鎖を断つための停止は、requirements.md のとおり自動では外さない。

## Alternatives considered

- **ADR-0013 のヘッダだけで済ませる。** 音声以外のクライアントは background のままで、同じ詰まりとラッチが起きうる。
- **ラッチを時間で外す（TTL）。** 日次ロールオーバのほうが、Pool の付与と同じ単位で損失の上限を説明できる。
- **すべてのラッチをロールオーバで外す。** 課金検知の停止まで外れてしまい、requirements.md の不変条件を破る。

## Consequences

**途中で切れた呼び出しの精算**

- 同期経路では、終端 usage が届く前に切断・異常終了すると、予約全額を `CONSUMED_UNRECOVERABLE` として write-off する（ADR-0010 と同じ）。実際の消費ではなく、見積もり額がそのまま消費として数えられる。
- 予約全額は、入力の上界と出力上限の和である。出力上限が未指定なら、モデルの `max_output_tokens`（例 128,000）が出力分になる。Codex のように上限を付けず、Esc で中断することが多いクライアントは、中断 1 回でこの全額を失う。気になるクライアントは `x-quotamiser-dispatch: background` を付けるか、`default_dispatch = "threshold"` に戻す。
- 音声 Bot は 120 秒の時間切れで接続を切るので、時間切れ 1 回につき予約全額（入力と出力 4096）を失う。

**ラッチ**

- 同期経路でも、終端イベントに `usage` が無ければ精算ラッチは立つ。ただし翌日には外れ、立ったこととその理由はログと `/admin/status` で見える。
- 精算ラッチは、立ってから最長でその日の終わりまで Pool を閉じる。早く開けたいときは、運用者が `/admin/latches/clear` で外す。

## References

- [ADR-0002](0002-background-dispatch-for-settlement.md)、[ADR-0010](0010-bounded-synchronous-responses.md)、[ADR-0013](0013-client-requested-synchronous-dispatch.md)
- [`../requirements/requirements.md`](../requirements/requirements.md) — 停止条件と安全ラッチ
