(quote (
    (file function (
        ("/" function-search-start panel-content "search")
        ("Enter" function-search-submit function-searching)
        ("Esc"   function-search-cancel function-searching)
        ("n" function-search-next function-has-matches "match")
        ("p" function-search-prev function-has-matches "match")))
    (file file (
        ("/" function-search-start (and function-visible panel-content) "search")
        ("n" function-search-next function-has-matches "match")
        ("p" function-search-prev function-has-matches "match")))))
