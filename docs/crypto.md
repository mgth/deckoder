# Cryptographie de Deckoder

Inventaire tenu à jour à chaque changement qui touche à la cryptographie.
Dernière revue : 2026-12-09.

## Où Deckoder en utilise

Un seul endroit : `net.http` des scripts Luau, pour les adresses `https://`
(`crates/deckoder-script/src/net.rs`). Le démon, l'éditeur, le socket IPC
(Unix, local) et le profil n'utilisent pas de cryptographie. `net.tcp` et les
adresses `http://` circulent en clair : à réserver au réseau local.

## TLS client (`net.http`)

| Élément | Choix |
|---|---|
| Bibliothèques | ureq 3.6 (HTTP), rustls 0.23 (TLS), aws-lc-rs 1.19 / aws-lc-sys 0.47 (primitives), rustls-platform-verifier 0.7 (certificats) |
| Construction d'aws-lc | copie intégrée, liée statiquement (`AWS_LC_SYS_USE_SYSTEM=0` dans `.cargo/config.toml`) |
| Versions | TLS 1.3 seulement : le fournisseur ne contient aucune suite TLS 1.2, rustls n'offre donc jamais TLS 1.2 |
| Échange de clés, dans l'ordre | X25519MLKEM768 (hybride post-quantique), puis P-384, X25519, P-256 |
| Suites | TLS_AES_256_GCM_SHA384, TLS_CHACHA20_POLY1305_SHA256 (pas d'AES-128) |
| Certificats | magasin du système, vérifiés par rustls-platform-verifier ; signatures acceptées : celles que propose le serveur (PKI web) |
| Clés | aucune clé durable : uniquement des clés de session TLS, en mémoire |

Contrôles :

- `net::tests::tls_is_1_3_only_with_the_hybrid_exchange_first` fige l'ordre
  des groupes et la liste des suites ;
- `net::tests::real_https_uses_tls_1_3_and_the_hybrid_exchange` (ignoré par
  défaut, il faut Internet) vérifie sur la page de trace de Cloudflare que la
  connexion négociée est en TLS 1.3 avec X25519MLKEM768 :

  ```bash
  cargo test -p deckoder-script real_https -- --ignored
  ```

La configuration est choisie dans un seul fichier (`crypto_provider()` de
`net.rs`) : changer d'algorithme ne touche pas au reste.

## Écarts connus

- Un serveur qui ne parle que TLS 1.2, ou qui n'accepte qu'AES-128-GCM, est
  refusé : la requête échoue avec une erreur de négociation. C'est voulu.
- Le repli classique (P-384, X25519, P-256) reste possible face à un serveur
  sans ML-KEM, faute de quoi la plupart des API web seraient inaccessibles.
