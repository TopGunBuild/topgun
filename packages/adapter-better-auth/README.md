# @topgunbuild/adapter-better-auth

Better Auth adapter for TopGun - a local-first, real-time database sync engine.

## Installation

```bash
npm install @topgunbuild/adapter-better-auth
```

## Usage

```typescript
import { betterAuth } from "better-auth";
import { topGunAdapter } from "@topgunbuild/adapter-better-auth";
import { TopGunClient } from "@topgunbuild/client";

const client = new TopGunClient({
  serverUrl: "ws://localhost:4000",
  // ... options
});

await client.start();

export const auth = betterAuth({
  database: topGunAdapter({
    client,
    modelMap: {
        user: "users",
        session: "sessions",
        account: "accounts",
        verification: "verifications"
    }
  }),
  // ... other better-auth options
});
```

## Close the maps to browsers

**The adapter's maps are ordinary TopGun maps, and they hold secrets:** `auth_account` holds password
hashes and provider tokens, `auth_session` the session tokens, `auth_verification` one-time codes.
Whoever can read `auth_session` can act as any signed-in user. Before you let an app client connect
to the same server, set permission policies that give it no access to any `auth_*` map (or to the
names you chose in `modelMap`). Use a client of its own for the auth server, with its own
credentials, never the one that runs in the browser.

## What an auth server can rely on

### Storage

Use one auth server process, with a storage that survives a restart.

- The adapter answers from its own client's memory and storage. With an empty storage, or in a
  second instance with a storage of its own, it does not see the users and sessions the first one
  wrote until its maps have synced with the TopGun server. A map syncs only once it is open, so
  after a start this can take until after the first requests.
- A second instance also learns of a change late: it can still accept a session that the first one
  has just signed out.
- TopGun ships a storage for browsers only (`IDBAdapter`). For a server, write an `IStorageAdapter`
  over a file or a database; an in-memory one loses every user and session at a restart.
- When the storage cannot be read, a request fails instead of saying that there is no such user. When
  it refuses a write, the request still succeeds, and the change is lost if the process ends before it
  is on the TopGun server.
- The client keeps the auth maps in memory, and every read goes through the whole map and the whole
  storage once: about 3 ms with 10 000 users and 35 ms with 100 000 (on a laptop, storage in
  memory; a slower storage adds its own time).

### Filters

- `contains`, `starts_with` and `ends_with` look for exactly the text given: `%`, `_`, `*` and `?` are
  ordinary characters. Upper and lower case count unless a clause says `mode: 'insensitive'`, which holds
  for every operator on texts. So the search in the admin plugin's list of users distinguishes case.
- A value that is not a text (`null`, a number) finds nothing in a text field.
- As with SQL, `ne` and `not_in` leave out rows without the field, and an empty text or an empty
  `not_in` list matches every row: `deleteMany` with `contains ''`, `starts_with ''`, `ends_with ''` or
  `not_in []` **deletes them all**. Check the value before you delete by it.
- A field whose stored name contains a dot, as with `user: { fields: { email: 'contact.email' } }`,
  cannot be used in a filter: a request that needs it, such as a sign-in, fails with an error that names
  the field. Give it a name without a dot. Rows already written keep the old name: write them again
  under the new one.

### One-time codes

- A code that was used is gone for every later request to the same process, also when the storage is
  slow.
- Two requests at the same moment: magic links and authorization codes work once, with
  better-auth 1.6 or later. For e-mail and phone codes better-auth itself first reads the code and
  then deletes it, so both requests can succeed, as with other databases.
- Two auth server processes can each accept the same code once.

### No transactions, no unique keys

- `transaction` runs its steps one after another and undoes nothing. If the process stops during a
  sign-up, a user without an account can remain.
- Nothing in the store keeps an e-mail address unique. better-auth looks for the user before it
  creates one, but two sign-ups at the same moment, or on two processes, can both succeed.
- A row created with an `id` that exists (`forceAllowId`) replaces the old one.
- `advanced.database.generateId: 'serial'` is refused, because devices that write offline cannot
  share a counter.
