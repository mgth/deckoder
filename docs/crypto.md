# Cryptographie de Deckoder

Inventaire tenu à jour à chaque changement qui touche à la cryptographie.
Dernière revue : 2026-12-09.

## Où Deckoder en utilise

Deux usages du même client TLS : `net.http` des scripts Luau, pour les
adresses `https://` (`crates/deckoder-script/src/net.rs`), et le
téléchargement des icônes des sites des touches web
(`crates/deckoder-script/src/favicon.rs`, mêmes réglages, requêtes GET
seulement). Le démon, l'éditeur, le socket IPC
(Unix, local) et le profil n'utilisent pas de cryptographie. Les secrets
(paramètres `secret` des scripts) sont confiés au trousseau du bureau, qui les
chiffre lui-même : voir plus bas. `net.tcp` et les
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

## Secrets (trousseau du bureau)

| Élément | Choix |
|---|---|
| Code | `crates/deckoder-platform/src/secrets.rs`, client de l'API Secret Service écrit sur zbus, sans bibliothèque cryptographique |
| Où sont les valeurs | portefeuille par défaut du trousseau (KWallet via ksecretd ici), attributs `application = deckoder` et `deckoder-secret = <nom>` ; le profil ne contient que le nom |
| Transport | session `plain` sur le bus de session de l'utilisateur : en clair sur ce bus local, que tout programme de l'utilisateur peut de toute façon interroger |
| Au repos | chiffrement propre au trousseau ; le portefeuille `kdewallet` de cette machine est en Blowfish-CBC, clé dérivée par PBKDF2-SHA512 (en-tête du fichier `.kwl` : chiffre 3, hachage 2) |
| En mémoire | le démon et l'éditeur gardent les valeurs lues tant qu'ils tournent ; elles ne sont ni journalisées ni écrites ailleurs |

La session chiffrée que prévoit la spécification Secret Service
(`dh-ietf1024-sha256-aes128-cbc-pkcs7` : Diffie-Hellman 1024 bits, AES-128)
n'est pas utilisée : elle est en dessous des règles du projet et n'apporte rien
sur un bus local. C'est pour l'éviter que Deckoder n'utilise pas la bibliothèque
`secret-service`, qui l'impose à la compilation.

Contrôle sur le vrai trousseau (écrit puis supprime un secret de test) :

```bash
cargo test -p deckoder-platform keyring -- --ignored
```

## Écarts connus

- Le chiffrement au repos de KWallet (Blowfish-CBC, bloc de 64 bits) n'est pas
  dans les algorithmes retenus (AES-256-GCM, ChaCha20-Poly1305). Il dépend de
  KDE, pas de Deckoder ; un portefeuille de type GPG le remplacerait par le
  chiffrement de GnuPG.

- Un serveur qui ne parle que TLS 1.2, ou qui n'accepte qu'AES-128-GCM, est
  refusé : la requête échoue avec une erreur de négociation. C'est voulu.
- Le repli classique (P-384, X25519, P-256) reste possible face à un serveur
  sans ML-KEM, faute de quoi la plupart des API web seraient inaccessibles.
