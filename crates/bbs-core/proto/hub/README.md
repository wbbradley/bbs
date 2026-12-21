# Vendored Hub protocol

Copied unchanged from github.com/neuralwatt/hub at commit 4f34e4d (branch
feat/d138-cc-replies, D138 cc; group reads from hub PR #52, D134; group
threads from hub PRs #62 and #63, D133; open thread replies from hub PR #70,
D137): `proto/msgproto/v1/messaging.proto`, and the federation stream
`proto/msgproto/v1/federation.proto` with the `security.proto` it imports.
`proto/bbs/integration/v1/integration.proto` is that commit's copy plus
BBS's D138 additions (`cc.v1`, `MessageOffer.destination` and
`HandoffResult.refused`), which Hub mirrors. Do not edit these files
otherwise; replace them with a newer Hub commit's copies and update this
note.
