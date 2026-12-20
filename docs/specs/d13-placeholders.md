# D13 — Secret placeholders at container start

`orchester.md` §12 ("Placeholders"), finding H2. Depends on D10.2, D8.5.
`keys.rhai` and `secrets.rhai` are deferred past v1 (Q2), so D13 is only
the placeholder resolution.

---

## D13.1

**Resolve placeholders against the container's own space and its ancestors.**

Steps:

1. New `crates/daemon/src/placeholders.rs`:
   ```rust
   pub(crate) fn resolve(
       env: &BTreeMap<String, String>,
       space: &SpacePath,
       lookup: impl Fn(&SecretPath) -> Option<Zeroizing<String>>,
   ) -> Result<BTreeMap<String, Zeroizing<String>>, PlaceholderError>
   ```
   - A placeholder is `${secret:<name>}` where `<name>` is a secret path as typed (`db_password` or `my-app/db_password`). Text outside placeholders is kept as is. `$${` is a literal `${` (escape), so a value can contain the characters.
   - Visibility (§12): a name with a scope resolves only if the scope is the container's space or one of its ancestors; a bare name looks for `<space>/<name>`, then each ancestor's `<ancestor>/<name>`, then the cluster-wide `<name>` — the nearest wins.
   - Resolution is one pass: placeholders inside a secret's value are never resolved (the value is inserted verbatim).
   - Errors: `PlaceholderError::NotVisible { name }` ("secret {name} is not visible from {space}"), `Unknown { name }`, `Malformed { at }`. Error texts never contain a value.
2. The reconciler resolves before `create_container` (passing values in `RunSpec::env`); a failure marks the replica failed with the error as its `message` in `status/<id>` and does not start it.

Tests (write first, `placeholders::tests`):

- `a_placeholder_is_replaced_inside_other_text` — `postgres://app:${secret:db_password}@db:5432` resolves.
- `the_nearest_scope_wins` — `my-app/api/x` beats `my-app/x` beats `x` for a container in `my-app/api`.
- `a_sibling_scope_is_not_visible` — a container in `my-app/api` asking for `my-app/workers/key` gets `NotVisible`.
- `a_literal_placeholder_obeys_the_same_rules` — typed text (not from `secret()`) resolves exactly like one from `secret()`.
- `placeholders_inside_a_secret_value_stay_as_they_are`.
- `an_escaped_placeholder_is_literal`.
- `errors_never_contain_a_value`.
- e2e `crates/e2e/tests/secrets.rs` `a_container_gets_its_secret_in_its_environment` — `secrets set my-app/greeting` = `hello`; deploy the test image with `env: #{ GREETING: secret("greeting") }` and `command: ["busybox", "sh", "-c", "echo $GREETING; exec busybox httpd -f -p 8080"]`; `logs` shows `hello`.
- e2e `a_container_cannot_read_a_sibling_spaces_secret` — `ps` shows the replica failed with "is not visible".
