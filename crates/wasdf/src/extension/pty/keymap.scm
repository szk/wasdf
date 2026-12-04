(quote (
    ;; `x` reuses the shell it last opened, `X` always makes a new one. `e`
    ;; overrides core's suspend-the-whole-TUI editor with one hosted in the
    ;; panel; the Extension layer outranks Core, and a user binding still
    ;; outranks both. Gated so turning the option off restores the core
    ;; behaviour rather than leaving `e` dead.
    (file file (
        ("x" (ext "pty" "shell") "shell")
        ("X" (ext "pty" "new-shell") "new shell")
        ("e" (ext "pty" "edit") (option "pty.edit-host") "edit")))
    ;; The same two keys from the function panel, so a released session can be
    ;; resumed or a second one opened without first stepping back to the file
    ;; panel. h/l are reclaimed there as well: horizontally scrolling a terminal
    ;; is meaningless, whereas stepping through the open sessions is not. The
    ;; panel's own content keys are off while a form holds it, so a released
    ;; session binds its scrolling (and Enter / q / Esc) itself; w/a/s still
    ;; drive the file cursor.
    (file function (
        ("j" scroll-down pty-released "scroll") ("Down" scroll-down pty-released)
        ("k" scroll-up pty-released "scroll") ("Up" scroll-up pty-released)
        ("g" scroll-top pty-released "top/bottom") ("G" scroll-bottom pty-released "top/bottom")
        ("Enter" open pty-released "open")
        ("q" hide-function-panel pty-released "hide") ("Esc" hide-function-panel pty-released)
        ("x" (ext "pty" "shell") "shell")
        ("X" (ext "pty" "new-shell") "new shell")
        ("h" (ext "pty" "prev") pty-released "session")
        ("Left" (ext "pty" "prev") pty-released)
        ("l" (ext "pty" "next") pty-released "session")
        ("Right" (ext "pty" "next") pty-released)
        ;; Delete the released session's slot (its child is stopped). This
        ;; takes `d` from the file cursor while a session is released.
        ("d" (ext "pty" "delete") pty-released "delete")))))
