Copies of the files the shared layout needs, so that a page loads nothing from
another server. They are unchanged from upstream; each has its license beside it.

| File                          | Source                                                                      | SHA-384 |
|-------------------------------|-----------------------------------------------------------------------------|---------|
| bootstrap-5.3.3.min.css       | https://cdn.jsdelivr.net/npm/bootstrap@5.3.3/dist/css/bootstrap.min.css     | `QWTKZyjpPEjISv5WaRU9OFeRpok6YctnYmDr5pNlyT2bRjXh0JMhjY6hW+ALEwIH` |
| bootstrap-5.3.3.bundle.min.js | https://cdn.jsdelivr.net/npm/bootstrap@5.3.3/dist/js/bootstrap.bundle.min.js | `YvpcrYf0tY3lHB60NNkmXc5s9fDVZLESaAA55NDzOxhy9GkcIdslK1eN7N6jIeHz` |
| htmx-2.0.4.min.js             | https://unpkg.com/htmx.org@2.0.4/dist/htmx.min.js                           | `HGfztofotfshcF7+8n44JQL2oJmowVChPTg48S+jvZoztPfvwD79OC/LTtG6dMp+` |

To upgrade one, put the version in its new name, and change the name in
`src/assets.rs` and `templates/base.html`. Browsers keep these files without
asking again, so a name must never be reused for different contents.
