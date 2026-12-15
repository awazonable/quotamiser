# ADR-0013: クライアントが同期実行を指定できるようにする

- Status: Accepted; under the synchronous default of [ADR-0014](0014-synchronous-by-default-and-recoverable-latches.md) the header also accepts `background`
- Date: 2026-12-15

## Context

[ADR-0010](0010-bounded-synchronous-responses.md) は、明示された `max_output_tokens` が `synchronous_max_output_tokens`（既定 512）以下のリクエストだけを同期実行にした。判定は出力上限だけで、入力の大きさは関係しない。

`max_output_tokens` には reasoning token が含まれる。音声チャット（zundamon-openclaw の開発 Bot、`gpt-5.6-terra`）は reasoning effort を指定しないので、既定の推論が走る。2026-12-15 に上限 512 で測ったところ、6 回中 4 回が reasoning だけで上限に達した（`incomplete: max_output_tokens`）。そのうち 2 回は本文が空だった。effort `low` でも会話ログ要約で reasoning が 534 token に達した。512 では音声の返事が欠ける。

一方、音声 Bot が出力上限 4096 で送ると background になる。background ではまず `response.queued` を返すので、数秒の待ちが入る。2026-12-15 17:03 には `queued` から戻らない応答が 6 分以上続き、Bot の音声ターンがすべて止まった（ADR-0002 で既知とした不具合の報告と同じ症状）。

しきい値を全体で上げると、Codex など大きな出力を出すクライアントまで同期になる。そうなると、切断のたびに大きな予約を write-off することになる。

## Decision

リクエストヘッダ `x-quotamiser-dispatch: synchronous` を受け付ける。

- ヘッダがあり、`max_output_tokens` が明示されていれば、しきい値に関係なく `background: false`（同期経路）で送る。精算は ADR-0010 の同期経路と同じで、通常完了なら終端 usage で精算する。切断、ストリーム異常終了、終端 usage の欠落では、予約全額を `CONSUMED_UNRECOVERABLE` として write-off する。
- `max_output_tokens` が未指定なら、ヘッダがあっても background のままにする。モデルの出力上限まるごとを write-off する危険を、クライアントの指定で負わせない。
- ヘッダが無ければ動きは変わらない（ADR-0010 のしきい値で決まる）。
- 値は `synchronous` だけを受け付ける（大文字小文字と前後の空白は無視する）。それ以外の値は 400 で拒否し、上流には何も送らない。綴りの誤りで黙って background に戻ることを防ぐ。

## Rationale

遅延と回収のどちらを優先するかを知っているのはクライアントである。音声は、切断時の回収よりも応答の速さを重視する。Codex は逆である。リクエストごとに選べれば、既定の安全側の動作を変えずに音声だけを速くできる。

## Alternatives considered

- **`synchronous_max_output_tokens` を 4096 に上げる。** 設定だけで済むが、全クライアントの 4096 以下のリクエストが同期になり、切断時の write-off が増える。
- **background をやめる。** ADR-0002 の目的（切断時の正確な精算と生成の停止）を捨てることになる。
- **音声側の上限を 512 に下げる。** 上の実測のとおり、reasoning で返事が欠ける。

## Consequences

- ヘッダを付けたクライアントが切断すると、予約全額（入力の上界と `max_output_tokens`）が失われる。音声 Bot は 30 秒でモデル呼び出しを打ち切るので、時間切れになるたびに上限 4096 ぶんを write-off しうる。時間切れの頻度を見て、上限か時間切れを調整する。
- ヘッダは認証済みのクライアントなら誰でも付けられる。失いうるのは予約全額までで、予約は台帳の枠内でしか作られない。日の枠を超えて消費することはない。
- 同期経路の入力見積もり（短い平坦テキストのバイト上界）は ADR-0010 のまま適用される。

## References

- [ADR-0002](0002-background-dispatch-for-settlement.md)、[ADR-0010](0010-bounded-synchronous-responses.md)
