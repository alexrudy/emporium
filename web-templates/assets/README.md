Copies of the files the shared layout needs, so that a page loads nothing from
another server. They are unchanged from upstream, except that those ending in
`.gz` are compressed; each has its license beside it.

| File                          | Source                                                                      | SHA-384, uncompressed |
|-------------------------------|-----------------------------------------------------------------------------|---------|
| bootstrap-5.3.3.min.css.gz    | https://cdn.jsdelivr.net/npm/bootstrap@5.3.3/dist/css/bootstrap.min.css     | `QWTKZyjpPEjISv5WaRU9OFeRpok6YctnYmDr5pNlyT2bRjXh0JMhjY6hW+ALEwIH` |
| bootstrap-5.3.3.bundle.min.js.gz | https://cdn.jsdelivr.net/npm/bootstrap@5.3.3/dist/js/bootstrap.bundle.min.js | `YvpcrYf0tY3lHB60NNkmXc5s9fDVZLESaAA55NDzOxhy9GkcIdslK1eN7N6jIeHz` |
| bootstrap-icons-1.13.2/bootstrap-icons.min.css.gz | https://cdn.jsdelivr.net/npm/bootstrap-icons@1.13.2/font/bootstrap-icons.min.css | `nWN3KqaaVcbEsCjLSV+2jMjh62Iny/+mN3srM8TZeM8N6aj7eDl5wwYggjAJ4/sJ` |
| bootstrap-icons-1.13.2/fonts/bootstrap-icons.woff2 | https://cdn.jsdelivr.net/npm/bootstrap-icons@1.13.2/font/fonts/bootstrap-icons.woff2 | `3244+MXg/RYJtpyex6rHizzzKnMvpfOn/NclFlkM8AIgKtYHT8CLQEJx6xyDFEpr` |
| htmx-2.0.4.min.js.gz          | https://unpkg.com/htmx.org@2.0.4/dist/htmx.min.js                           | `HGfztofotfshcF7+8n44JQL2oJmowVChPTg48S+jvZoztPfvwD79OC/LTtG6dMp+` |

Compress a file with `gzip -9n`, which leaves out its name and time. To check one
against the table:

    gunzip -c htmx-2.0.4.min.js.gz | openssl dgst -sha384 -binary | base64

To upgrade one, put the version in its new name, and change the name in
`src/assets.rs` and `templates/base.html`. Browsers keep these files without
asking again, so a name must never be reused for different contents. The icons'
stylesheet names its font relative to itself, so the version is in the name of
the directory which holds both. It also names a `.woff` for browsers too old for
`.woff2`, which isn't here.
