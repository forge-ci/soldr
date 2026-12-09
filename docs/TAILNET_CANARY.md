# Archive peer canary

Use two Linux x86-64 or ARM64 hosts on different networks. Run Soldr as an
ordinary user on both hosts and put at least one behind NAT. Each host needs
its own ephemeral Headscale preauthorization key for `tag:soldr-canary`.
The Headscale operator can mint them with
`headscale preauthkeys create --user forge --tags tag:soldr-canary --ephemeral --expiration 24h`.
Transfer each key through your secret store and place it in a private file on
its host. The file should contain only the key and have mode `0600`.

On each host, start the private daemon and verify that the status shows a
Tailnet IP and a localhost SOCKS5 address.

```bash
soldr tailnet up --login-server https://hs.forge-ci.com \
  --authkey-file "$canary_key_file" --ephemeral-canary
soldr tailnet status
soldr proxy serve --store "$canary_store" --peer-listen tailnet:7878 \
  --peer-allow-canary
```

Alternatively, store the key in the Linux Secret Service under the attribute
`soldr-tailnet` and pass its value as `--authkey-keyring <name>`. Soldr uses a
private temporary key file for the login call. The `tailscale` process receives
only the key's file path.

With both listeners running, use a second terminal on each host to probe the
other host. Use its advertised Tailnet IP and the same port as its listener.
Record the result and the direct or relay path reported on both hosts.

```bash
soldr proxy peer-probe "$other_tailnet_ip:7878"
```

Record a network trace or the Soldr connection logs to verify that the canaries
used Headscale and the peer path. Verify that neither canary contacted Signal.
Stop both proxy processes, run `soldr tailnet down` on each host, and revoke any
unused keys.
