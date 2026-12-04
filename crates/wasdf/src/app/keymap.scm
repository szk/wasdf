(quote (
    (file file (
        ("w" cursor-up "cursor") ("a" cursor-left "cursor") ("s" cursor-down "cursor") ("d" cursor-right "cursor")
        ;; The arrows are the file cursor too; unlabelled, so the chip stays `wasd`.
        ("Up" cursor-up) ("Left" cursor-left) ("Down" cursor-down) ("Right" cursor-right)
        ("Enter" activate)
        ("k" func-up) ("j" func-down) ("h" func-left) ("l" func-right)
        ("Space" toggle-select "select") ("e" activate) ("z" command-palette "palette")
        ;; f: deep search (recursive walk) on a real directory; shallow filter
        ;; (rank the listing already on screen, no I/O) on a virtual one, where
        ;; there is nothing for the walk to read. See doc/UI.md.
        ("f" file-search (and (not filter-maxed) (not cwd-virtual)) "find")
        ("f" filter-list (and (not filter-maxed) cwd-virtual) "filter")
        ("W" cursor-top) ("S" cursor-bottom) ("Ctrl-a" select-all)
        ("E" start-edit "Edit full")
        ("@" toggle-vfs-root "Menu")
        ("~" (navigate-to "~"))
        ("," cycle-function-panel "panel") ("." toggle-dotfiles) ("v" cycle-list-layout)
        ;; Confirming a file-search query lands its matches straight in this
        ;; same "file file" scope (see reducer.rs's commit_file_search) — every
        ;; key above already works on them. Esc steps back one filter level
        ;; while one is active (has-filter beats the unconditioned binding
        ;; below by specificity), else clears the selection as always.
        ("Esc" clear-filter (and has-filter (not cmdop-active)))
        ("Esc" clear-selection) ("r" refresh)
        ("Backspace" delete-selected) ("Delete" delete-selected "delete") ("?" key-list "help")
        ("Tab" focus-next-panel) ("Shift-Tab" focus-prev-panel) ("q" quit "quit") ("Q" quit-cd) ("Ctrl-c" quit)))
    (file function (
        ;; wasd always targets the file panel, so pressing it from the function
        ;; panel moves the file cursor and (via intent_focus) returns focus there.
        ("w" cursor-up "cursor") ("a" cursor-left "cursor") ("s" cursor-down "cursor") ("d" cursor-right "cursor")
        ("?" key-list "help")
        ("j" scroll-down panel-content "scroll") ("Down" scroll-down panel-content)
        ("k" scroll-up panel-content "scroll")   ("Up" scroll-up panel-content)
        ("h" func-left panel-content "◂▸")   ("Left" func-left panel-content)
        ("l" func-right panel-content "◂▸")  ("Right" func-right panel-content)
        ("g" scroll-top panel-content "top/bottom")  ("G" scroll-bottom panel-content "top/bottom")
        ("n" toggle-line-numbers panel-content "line#")
        ("Enter" open panel-content "open")
        ("Enter" set-sublayout-content sublayout-exec)
        ("Ctrl-c" kill-process sublayout-exec)
        ("," cycle-function-panel panel-content) ("Esc" hide-function-panel panel-content)
        ("q" hide-function-panel panel-content "hide")))
        ;; CmdOp's builder keys are at the end of this file (gated by cmdop-active).
    (select #f (
        ("Enter" confirm "confirm/next") ("Esc" cancel "cancel") ("?" key-list select-phase-navigate "help")
        ("Ctrl-n" cursor-down) ("Down" cursor-down) ("Ctrl-p" cursor-up) ("Up" cursor-up)
        ("w" cursor-up    select-phase-navigate "cursor") ("a" cursor-left  select-phase-navigate "cursor")
        ("s" cursor-down  select-phase-navigate "cursor") ("d" cursor-right select-phase-navigate "cursor")
        ("W" cursor-top   select-phase-navigate) ("S" cursor-bottom select-phase-navigate)
        ("v" cycle-list-layout select-phase-navigate)
        ;; Shallow refine: rank the current result view (deep file-search, or
        ;; an earlier filter/refine) further, in place. See doc/UI.md.
        ("f" select-refine (and select-phase-navigate select-has-view))
        ("Space" toggle-select select-phase-navigate "mark") ("q" cancel select-phase-navigate)))
    ;; The key list (`?`): a sheet to scroll and close, nothing else. Keys the
    ;; general Select scope binds are pinned to noop here so they do nothing.
    (select:key-list #f (
        ("w" cursor-up "scroll") ("a" cursor-left "scroll") ("s" cursor-down "scroll") ("d" cursor-right "scroll")
        ("Up" cursor-up) ("Left" cursor-left) ("Down" cursor-down) ("Right" cursor-right)
        ("Esc" cancel "close") ("q" cancel "close") ("Enter" cancel "close")
        ("Space" noop) ("v" noop) ("f" noop) ("?" noop) ("W" noop) ("S" noop)
        ("Ctrl-n" noop) ("Ctrl-p" noop)))
    (policy #f (
        ("y" confirm "confirm") ("Enter" confirm "confirm") ("n" cancel "cancel") ("Esc" cancel "cancel")
        ("?" key-list "help")))
    (input-form #f (
        ("Enter" confirm "confirm") ("Esc" cancel "cancel") ("?" key-list (not input-form-typing) "help")
        ;; Structured navigation (Bool/Choice/Int/Color, and List while
        ;; browsing rows) — gated off while typing (Text, or a List row's
        ;; nested edit) so those keys fall through to tui-input instead.
        ("w" cursor-up    (not input-form-typing)) ("Up" cursor-up    (not input-form-typing))
        ("s" cursor-down  (not input-form-typing)) ("Down" cursor-down (not input-form-typing))
        ("Left" cursor-left (not input-form-typing)) ("Right" cursor-right (not input-form-typing))
        ("W" cursor-top (not input-form-typing)) ("S" cursor-bottom (not input-form-typing))
        ("Home" cursor-top (not input-form-typing)) ("End" cursor-bottom (not input-form-typing))
        ("Space" toggle-select (not input-form-typing))
        ("PageUp" page-up (not input-form-typing)) ("PageDown" page-down (not input-form-typing))
        ;; "a"/"d" mean cursor-left/right everywhere except List's row-browsing,
        ;; where they add/remove a row instead (List has no left/right concept).
        ("a" cursor-left  (and (not input-form-typing) (not input-form-list-browsing)))
        ("d" cursor-right (and (not input-form-typing) (not input-form-list-browsing)))
        ("a" add-item input-form-list-browsing)
        ("d" remove-item input-form-list-browsing)
        ("Delete" remove-item input-form-list-browsing)
        ("Backspace" remove-item input-form-list-browsing)))
    ;; CmdOp, the built-in command builder (doc/CMDOP.md).
    
    (file file (
        ("c" (ext "cmdop" "start-copy") "copy")
        ("m" (ext "cmdop" "start-move") "move")
        ("R" (ext "cmdop" "start-rename") "rename")
        ("M" (ext "cmdop" "start-create") "create")))
;; While the builder is open (cmdop-active) its keys work from either panel,
    ;; so they are bound in both scopes (a panel-specific binding beats a #f
    ;; one). wasd / W / S / f stay on the file side — they choose the sources —
    ;; and jk / hl / arrows / "/" drive the form. Enter runs the operation even
    ;; from the file panel: the one file-panel key whose meaning changes.
    ;; Space is by focus: select a source in the file panel, toggle an option
    ;; in the form. doc/CMDOP.md.
    (file file (
        ("Enter" (ext "cmdop" "confirm") cmdop-active "run")
        ("j" (ext "cmdop" "down") cmdop-active "choose") ("k" (ext "cmdop" "up") cmdop-active "choose")
        ("Down" (ext "cmdop" "down") cmdop-active) ("Up" (ext "cmdop" "up") cmdop-active)
        ("h" (ext "cmdop" "parent") (and cmdop-active cmdop-browsing) "folder")
        ("l" (ext "cmdop" "descend") (and cmdop-active cmdop-browsing) "folder")
        ("Left" (ext "cmdop" "parent") (and cmdop-active cmdop-browsing))
        ("Right" (ext "cmdop" "descend") (and cmdop-active cmdop-browsing))
        ("n" (ext "cmdop" "name") (and cmdop-active cmdop-named) "name")
        ("e" (ext "cmdop" "edit-command") cmdop-active "command")
        ("/" (ext "cmdop" "filter-start") (and cmdop-active cmdop-browsing) "search")
        ("q" (ext "cmdop" "cancel") cmdop-active "cancel")
        ("Esc" (ext "cmdop" "cancel") cmdop-active "cancel")))
    (file function (
        ("Enter" (ext "cmdop" "confirm") cmdop-active "run")
        ("j" (ext "cmdop" "down") cmdop-active "choose") ("k" (ext "cmdop" "up") cmdop-active "choose")
        ("Down" (ext "cmdop" "down") cmdop-active) ("Up" (ext "cmdop" "up") cmdop-active)
        ("h" (ext "cmdop" "parent") (and cmdop-active cmdop-browsing) "folder")
        ("l" (ext "cmdop" "descend") (and cmdop-active cmdop-browsing) "folder")
        ("Left" (ext "cmdop" "parent") (and cmdop-active cmdop-browsing))
        ("Right" (ext "cmdop" "descend") (and cmdop-active cmdop-browsing))
        ("n" (ext "cmdop" "name") (and cmdop-active cmdop-named) "name")
        ("e" (ext "cmdop" "edit-command") cmdop-active "command")
        ("/" (ext "cmdop" "filter-start") (and cmdop-active cmdop-browsing) "search")
        ("q" (ext "cmdop" "cancel") cmdop-active "cancel")
        ("Esc" (ext "cmdop" "cancel") cmdop-active "cancel")
        ("Space" (ext "cmdop" "space") cmdop-active "option")
        ("W" cursor-top cmdop-active) ("S" cursor-bottom cmdop-active)
        ("f" file-search (and cmdop-active (not filter-maxed) (not cwd-virtual)) "find")
        ("f" filter-list (and cmdop-active (not filter-maxed) cwd-virtual) "filter")
        ("," cycle-function-panel cmdop-active)))))
