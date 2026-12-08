# Model discovery design

Vendor IDs identify presets and, where available, their models.dev entries.
Tenant-specific presets store a base URL template. Origin lookup compares the
scheme, host, and effective port, including the resource host for Azure.

Catalog listing and single-model lookup share validation. Listing reads the
cache once and applies the source's staleness policy.

Discovery has a separate streaming GET transport contract. The reqwest
implementation requires a configured origin and disables redirects. Cursor
values go into query parameters. Each response has a ten-second timeout and a
4 MiB cap. If page ten still has a cursor, discovery fails with an error.

A successful empty discovery result gives an empty list. With discovery
unavailable, the catalog supplies models with declared tool and text output
support. Gemini reports input and output caps independently. The merge keeps
these values without inferring a total context window. Profile resolution
uses the existing catalog layers, so explicit limits take precedence.
