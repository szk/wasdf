;; Archive keys, file panel. `p` unpacks: the whole archive under the cursor,
;; or inside an archive the targets (members). `P` packs the targets. While
;; the content search has matches, `p` stays the preview's previous match.
(quote (
    (file file (
        ("p" (ext "archive" "unpack") (and cursor-is-archive (not in-archive) (not function-has-matches)) "unpack")
        ("p" (ext "archive" "extract") (and in-archive (not function-has-matches)) "unpack")
        ("P" (ext "archive" "pack") (not cwd-virtual) "pack")
        ("P" (ext "archive" "pack-virtual") in-archive)))))
