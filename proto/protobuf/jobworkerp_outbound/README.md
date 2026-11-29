# jobworkerp_outbound

Interfaces that jobworkerp **calls** and other servers **implement**.

The `jobworkerp.*` packages define what a jobworkerp server serves to its
clients. The packages here go the other way: jobworkerp acts as the client,
and a server that wants to work with jobworkerp nodes implements them.
They are kept apart so that the direction of each definition is clear.

Packages are named `jobworkerp_outbound.<role>.<version>`. A change that
breaks existing implementations goes into a new version next to the old one.

| Package | Implemented by | Called by |
|---|---|---|
| `jobworkerp_outbound.registry.v1` | A registry of jobworkerp nodes (e.g. jobworkerp-conductor) | grpc-front and all-in-one when `CONDUCTOR_URL` is set |
