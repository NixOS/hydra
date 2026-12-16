Configuration
=============

This chapter is a collection of configuration snippets for different scenarios.

Hydra reads its configuration in either of two formats, chosen by the file's
extension:

- `hydra.conf` --- the Apache-style syntax Hydra has always used, parsed by
  `Config::General`, which has [a pretty thorough documentation on their file
  format](https://metacpan.org/pod/Config::General#CONFIG-FILE-FORMAT).
  Hydra calls that parser with the following options:
  - `-UseApacheInclude => 1`
  - `-IncludeAgain => 1`
  - `-IncludeRelative => 1`

- `hydra.json` --- the same settings written as JSON.
  A repeated block in the Apache-style syntax is a JSON array, and a single block is a JSON object.
  The two formats produce the same configuration, so nothing behaves differently depending on which you choose.

`HYDRA_CONFIG` names the file to read.
Without it Hydra looks for `hydra.json` and then `hydra.conf` in its state directory.

Whichever you use, `hydra-config` reads the configuration and prints it as JSON, exiting non-zero if it cannot be parsed.
It is the way to check a file before restarting anything:

```console
$ hydra-config /var/lib/hydra/hydra.json
$ hydra-config | jq -r '.compress_build_logs_compression // ""'
zstd
```

Because the output is JSON whichever format the input was, `jq` is how a script reads one setting without knowing how the file is written.
Given several files it folds them together the way `includes` does, so a whole deployment's configuration can be checked at once.

It also refuses any configuration that keeps a secret where anyone can read it:

```console
$ hydra-config /var/lib/hydra/hydra.json
hydra-config: /var/lib/hydra/hydra.json is world-readable and sets `github_authorization'.
```

See [Including files](#including-files) below for where those settings belong instead.

`hydra-config` also makes sure that world-readable settings files do not contain secrets, in support of the idiom described in the next section.

Including files
---------------

Secrets must not go in your main configuration file.
This is **IMPORTANT** because that is how you keep your **secrets** out of the **Nix store**.
Hopefully this got your attention 😌

This:
```apache
<github_authorization>
NixOS = Bearer gha-secret😱secret😱secret😱
</github_authorization>
```
should **NOT** be in `hydra.conf`.

And likewise,
```json
{
  "github_authorization": {
    "NixOS": "Bearer gha-secret😱secret😱secret😱"
  }
}
```
should **NOT** be in `hydra.json`.

`hydra.conf` is rendered in the Nix store and is therefore world-readable.

Instead, the above should be written to a file outside the Nix store by other means (manually, using Nixops' secrets feature, etc) and read from there.
Both formats can do that, by different means.

`hydra.conf` uses `Config::General`'s Apache-style directive:
```apache
Include /run/keys/hydra/github_authorizations.conf
```

For JSON configuration files, we allow wrapping the entire settings object, naming the files to be read alongside them:
```json
{
  "includes": [ "/run/keys/hydra/github_authorizations.conf" ],
  "settings": { "max_servers": 25 }
}
```

The wrapper is optional and must hold nothing but those two keys; a JSON file with neither a `settings` nor an `includes` key is read exactly as it always was.
An included file is settings, in whichever format its own extension names, which is why the example above can read its secrets from an Apache-style file.
A JSON one may wrap in turn.

Blocks combine and repeated blocks append, so a file holding only the secret part of a block adds to what the main file says about it rather than replacing it.
A single setting given in two files is an error rather than one of them quietly winning.

`hydra-config` knows which settings hold a secret and will tell you if one of them is in a file anyone can read, which is the mistake this section exists to prevent.
Run it after changing your configuration and before restarting anything.

NixOS module
------------

The NixOS module writes `hydra.json` from the structured `services.hydra-dev.settings` option, and does not generate the Apache-style syntax at all.
Anything it writes is world-readable in the Nix store, so secrets go in `services.hydra-dev.includes`, which names files deployed by other means.

The NixOS module validates the final configuration using `hydra-config`, so you don't need to start hydra in order to see if your configuration is valid.
Since the NixOS module will only populate files in the Nix store, this is also very useful to make sure your NixOS configuration doesn't accidentally include secrets.

Serving behind reverse proxy
----------------------------

To serve hydra web server behind reverse proxy like *nginx* or *httpd* some additional configuration must be made.

Edit your `hydra.conf` file in a similar way to this example:

```conf
using_frontend_proxy 1
base_uri example.com
```

`base_uri` should be your hydra servers proxied URL.
If you are using Hydra nixos module then setting `settings.base_uri` option should be enough.

You also need to configure your reverse proxy to pass `X-Request-Base` to hydra, with the same value as `base_uri`.
This also covers the case of serving Hydra with a prefix path, as in [http://example.com/hydra]().

For example if you are using nginx, then use configuration similar to following:

    server {
        listen 433 ssl;
        server_name example.com;
        .. other configuration ..
        location /hydra/ {

            proxy_pass http://127.0.0.1:3000/;

            proxy_set_header  Host              $host;
            proxy_set_header  X-Real-IP         $remote_addr;
            proxy_set_header  X-Forwarded-For   $proxy_add_x_forwarded_for;
            proxy_set_header  X-Forwarded-Proto $scheme;
            proxy_set_header  X-Request-Base    /hydra;
        }
    }

Note the trailing slash on the `proxy_pass` directive, which causes nginx to strip off the `/hydra/` part of the URL before passing it to hydra.

Populating a Cache
------------------

A common use for Hydra is to pre-build and cache derivations which take a long time to build.
While it is possible to direcly access the Hydra server's store over SSH, a more scalable option is to upload built derivations to a remote store like an [S3-compatible object store](https://nixos.org/manual/nix/stable/command-ref/new-cli/nix3-help-stores.html#s3-binary-cache-store).
The queue runner signs and uploads build outputs to the stores in `remoteStoreAddr`, as they are built:

```nix
services.hydra-queue-runner-dev = {
  settings.remoteStoreAddr = [
    "s3://cache-bucket-name?compression=zstd&parallel-compression=true&write-nar-listing=1&ls-compression=br&log-compression=br"
  ];
  signingKeyFiles = [ "/path/to/cache/private/key" ];
};
```

`signingKeyFiles` passes the keys to the queue runner as systemd credentials, so the key files should be owned by root with mode 0400.
Don't make them readable by any Hydra user or the `hydra` group, because the evaluator, the web app and `hydra-notify` with its RunCommand hooks run as those.

This example uses [Zstandard](https://github.com/facebook/zstd) compression on derivations to reduce CPU usage on the server, but [Brotli](https://brotli.org/) compression for derivation listings and build logs because it has better browser support.

See [`nix help stores`](https://nixos.org/manual/nix/stable/command-ref/new-cli/nix3-help-stores.html) for a description of the store URI format.

Statsd Configuration
--------------------

By default, Hydra will send stats to statsd at `localhost:8125`.
Point Hydra to a different server via:

```
<statsd>
  host = alternative.host
  port = 18125
</statsd>
```

hydra-notify's Prometheus service
---------------------------------

hydra-notify supports running a Prometheus webserver for metrics.
The exporter does not run unless a listen address and port are specified in the hydra configuration file, as below:

```conf
<hydra_notify>
  <prometheus>
    listen_address = 127.0.0.1
    port = 9199
  </prometheus>
</hydra_notify>
```

hydra-queue-runner's Prometheus service
---------------------------------------

hydra-queue-runner supports running a Prometheus webserver for metrics.
The exporter's address defaults to exposing on `127.0.0.1:9198`, but is also configurable through the hydra configuration file and a command line argument, as below.
A port of `:0` will make the exposer choose a random, available port.

```conf
queue_runner_metrics_address = 127.0.0.1:9198
# or
queue_runner_metrics_address = [::]:9198
```

```shell
$ hydra-queue-runner --prometheus-address 127.0.0.1:9198
# or
$ hydra-queue-runner --prometheus-address [::]:9198
```

Overflow binary cache (optional)
--------------------------------

The queue runner can upload builds of selected jobsets to a separate "overflow"
S3 bucket, for example to keep large staging rebuilds out of the main cache.
A step is uploaded to the overflow bucket only when every jobset referencing it
is listed. Shared steps go to the default bucket.

When a build from a regular jobset needs outputs that only exist in the overflow bucket, the queue runner copies them to the default bucket server-side instead of rebuilding.
For that, both buckets must be on the same S3 endpoint,
and the default bucket's credentials need read access to the overflow bucket.

Configured in `queue-runner.toml`:

```toml
[overflowStore]
store = "s3://hydra-overflow?region=eu-west-1"
jobsets = ["nixpkgs:staging-next"]
```

Ad hoc builds (optional, experimental)
--------------------------------------

Hydra normally only builds what its evaluator queues.
The optional `hydra-ad-hoc` service, new and still experimental, additionally lets a Nix client submit builds directly.
It serves the nix daemon protocol on a Unix socket, so from the client's point of view the whole Hydra deployment is one giant nix daemon.
A derivation realised through it is filed as a Hydra build under a hidden `adhoc/adhoc` jobset and built by the queue runner and its builders.
Read operations and store uploads are proxied to the upstream nix-daemon.

Nothing inside Hydra uses this socket.
It exists for ad hoc jobs and ad hoc store usage from outside, and can be left disabled.
Expect its interface and limitations to change.

On NixOS, enable it alongside the queue runner:

```nix
{
  services.hydra-ad-hoc-dev.enable = true;
}
```

This creates `/run/hydra-ad-hoc/socket`, with a `hydra-ad-hoc` group of its own.
Add the users who may submit builds to that group.
It is separate from `hydra`, the group Hydra's services run as, on purpose: this socket is for use from outside Hydra.

Be aware of what membership grants.
The daemon is a trusted user of the upstream nix-daemon, and it forwards uploads and build requests on a client's behalf without any checks of its own yet.
So, until the daemon gains its own access control, anyone in the `hydra-ad-hoc` group is effectively a trusted Nix user on the coordinator, and the group should be handed out as carefully as `trusted-users`.

The service reads `/etc/hydra/ad-hoc.toml`, generated from `services.hydra-ad-hoc-dev.settings` (`dbUrl`, `maxDbConnections`, `upstreamSocket`, `storeDir`, `hydraDataDir`).
The defaults suit a single-host install.

A client then points its store at the socket:

```console
$ nix-store --store unix:///run/hydra-ad-hoc/socket --realise /nix/store/...-hello.drv
```

The `.drv` must be in the coordinator's store; a `nix-build` of an expression uploads it through the daemon as part of instantiation.
Content-addressed and dynamic derivations work too: the daemon answers output-path queries from what the queue runner recorded, and builds a dynamic derivation's producer first.

While the client waits, the daemon streams the build's progress back to it the way a local build would report it.
Each build step the queue runner dispatches appears as a build activity, and the step's log lines follow as they are written.
So `nix build -L` shows the log live, and `--log-format bar-with-logs` does the same for the classic commands.
The daemon reads the logs from `hydraDataDir`, so it has to run on the same host as the queue runner.

Using LDAP as authentication backend (optional)
-----------------------------------------------

Instead of using Hydra's built-in user management you can optionally use LDAP to manage roles and users.

This is configured by defining the `<ldap>` block in the configuration file.
In this block it's possible to configure the authentication plugin in the `<config>` block.
All options are directly passed to `Catalyst::Authentication::Store::LDAP`.
The documentation for the available settings can be found [here](https://metacpan.org/pod/Catalyst::Authentication::Store::LDAP#CONFIGURATION-OPTIONS).

Note that the bind password (if needed) should be supplied as an included file to prevent it from leaking to the Nix store.

Roles can be assigned to users based on their LDAP group membership.
For this to work `use_roles = 1` needs to be defined for the authentication plugin.
LDAP groups can then be mapped to Hydra roles using the `<role_mapping>` block.

Example configuration:
```
<ldap>
  <config>
    <credential>
      class = Password
      password_field = password
      password_type = self_check
    </credential>
    <store>
      class = LDAP
      ldap_server = localhost
      <ldap_server_options>
        timeout = 30
      </ldap_server_options>
      binddn = "cn=root,dc=example"
      include ldap-password.conf
      start_tls = 0
      <start_tls_options>
        verify = none
      </start_tls_options>
      user_basedn = "ou=users,dc=example"
      user_filter = "(&(objectClass=inetOrgPerson)(cn=%s))"
      user_scope = one
      user_field = cn
      <user_search_options>
        deref = always
      </user_search_options>
      # Important for role mappings to work:
      use_roles = 1
      role_basedn = "ou=groups,dc=example"
      role_filter = "(&(objectClass=groupOfNames)(member=%s))"
      role_scope = one
      role_field = cn
      role_value = dn
      <role_search_options>
        deref = always
      </role_search_options>
    </store>
  </config>
  <role_mapping>
    # Make all users in the hydra_admin group Hydra admins
    hydra_admin = admin
    # Allow all users in the dev group to eval jobsets, restart jobs and cancel builds
    dev = eval-jobset
    dev = restart-jobs
    dev = cancel-build
  </role_mapping>
</ldap>
```

Then, place the password to your LDAP server in `/var/lib/hydra/ldap-password.conf`:

```
bindpw = the-ldap-password
```

### Debugging LDAP

Set the `debug` parameter under `ldap.config.ldap_server_options.debug`:

```
<ldap>
  <config>
    <store>
      <ldap_server_options>
        debug = 2
      </ldap_server_options>
    </store>
  </config>
</ldap>
```

### Legacy LDAP Configuration

Hydra used to load the LDAP configuration from a YAML file in the `HYDRA_LDAP_CONFIG` environment variable.
This behavior is deperecated and will be removed.

When Hydra uses the deprecated YAML file, Hydra applies the following default role mapping:

```
<ldap>
  <role_mapping>
    hydra_admin = admin
    hydra_bump-to-front = bump-to-front
    hydra_cancel-build = cancel-build
    hydra_create-projects = create-projects
    hydra_restart-jobs = restart-jobs
  </role_mapping>
</ldap>
```

Note that configuring both the LDAP parameters in the hydra.conf and via the environment variable is a fatal error.

Turning off Hydra's own user management
---------------------------------------

By default anyone with a Hydra account can sign in with a user name and a password.
Set

```
local_auth_enabled = 0
```

to turn that off, for a Hydra whose users are meant to come from somewhere else.

This does not affect [LDAP](#using-ldap-as-authentication-backend-optional), which is a
separate backend that happens to use the same form: with LDAP configured, the form
stays, labelled *"Sign in with LDAP"*, and works as before.
It does not affect [OIDC](oidc.md) or GitHub either, which have endpoints of their own.

Turning off the password form leaves nobody able to sign in at all if no other
method is configured, which on a private Hydra means nobody gets in; Hydra warns
about that at startup.

Local accounts are not deleted by this and `hydra-create-user` still works, so
switching it back on needs no changes to the users.

Single sign-on with OIDC
-----------------------

Hydra can delegate login to one or more OpenID Connect providers, configured in the `<oidc>` block:

```
<oidc>
  <provider authentik>
    display_name = "Authentik"
    discovery_url = "https://authentik.example.com/application/o/hydra/.well-known/openid-configuration"
    client_id = "hydra"
    client_secret_file = "/var/lib/hydra/secrets/authentik-client-secret"
    role_claim = "groups"
    <role_mapping>
      hydra-admins = admin
      hydra-builders = create-projects
      hydra-builders = eval-jobset
    </role_mapping>
  </provider>
</oidc>
```

The `role_mapping` block translates the values the IdP sends in its role claim into Hydra roles, so
the two need not use the same names. Hydra validates the mapping at startup.

See the [OIDC documentation](oidc.md) for all settings, role handling, sign-out, and examples for Authentik and GitHub.

Webhook Authentication
---------------------

Hydra supports authenticating webhook requests from GitHub and Gitea to prevent unauthorized job evaluations.
Webhook secrets should be stored in separate files outside the Nix store for security using Config::General's include mechanism.

In your main `hydra.conf`:
```apache
<webhooks>
  Include /var/lib/hydra/secrets/webhook-secrets.conf
</webhooks>
```

Then create `/var/lib/hydra/secrets/webhook-secrets.conf` with your actual secrets:
```apache
<github>
  secret = your-github-webhook-secret
</github>
<gitea>
  secret = your-gitea-webhook-secret
</gitea>
```

For multiple secrets (useful for rotation or multiple environments), use an array:
```apache
<github>
  secret = your-github-webhook-secret-prod
  secret = your-github-webhook-secret-staging
</github>
```

**Important**: The secrets file should have restricted permissions (e.g., 0600) to prevent unauthorized access.
See the [Webhooks documentation](webhooks.md) for detailed setup instructions.

Embedding Extra HTML
--------------------

Embed an analytics widget or other HTML in the `<head>` of each HTML document via:

```conf
tracker = <script src="...">
```
