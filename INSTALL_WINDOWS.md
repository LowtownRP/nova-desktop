# Installer **Nova Desktop** sur Windows (`.exe` direct via GitHub Releases)

Ce dépôt ne contient **aucune IP serveur, aucun secret ni aucune clé privée** : tu peux le pousser tel quel sur un dépôt GitHub public. Toutes les commandes ci-dessous sont compatibles **Windows PowerShell 5.1** (une commande par ligne, sans CRLF parasite).

> **Rust / `cargo` sur Windows est totalement optionnel** si tu compiles ton premier `.exe` via GitHub Actions (sans auto-update signé).

---

## Étape 1 — Inscrire ta clé SSH Windows dans `nova-tunnel` (idempotent & sans CRLF)

```powershell
$VpsIp = "<IP_VPS>"
if (-not (Test-Path "$env:USERPROFILE\.ssh\id_ed25519")) {
    ssh-keygen -t ed25519 -f "$env:USERPROFILE\.ssh\id_ed25519"
}
$PubKey = (Get-Content "$env:USERPROFILE\.ssh\id_ed25519.pub" -Raw).Trim()
$AuthLine = 'no-pty,no-agent-forwarding,no-X11-forwarding,permitopen="127.0.0.1:3000" ' + $PubKey
$B64 = [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($AuthLine))
@'
set -euo pipefail
mkdir -p /home/nova-tunnel/.ssh
chmod 700 /home/nova-tunnel/.ssh
touch /home/nova-tunnel/.ssh/authorized_keys
LINE=$(printf '%s' '__B64__' | base64 -d | tr -d '\r')
grep -qxF -- "$LINE" /home/nova-tunnel/.ssh/authorized_keys || printf '%s\n' "$LINE" >> /home/nova-tunnel/.ssh/authorized_keys
chown -R nova-tunnel:nova-tunnel /home/nova-tunnel/.ssh
chmod 600 /home/nova-tunnel/.ssh/authorized_keys
'@.Replace('__B64__', $B64) | ssh root@$VpsIp "tr -d '\r' | bash -s"
```

> **Si ta clé SSH possède une passphrase** : comme Nova lance `ssh.exe` en mode non interactif (`BatchMode=yes`), active l'agent SSH Windows une seule fois (PowerShell administrateur) puis ajoute ta clé :
> ```powershell
> Set-Service -Name ssh-agent -StartupType Automatic
> Start-Service ssh-agent
> ssh-add "$env:USERPROFILE\.ssh\id_ed25519"
> ```

## Étape 2 — Récupérer ton `UI_ACCESS_TOKEN` (à ne jamais commiter dans Git)

```powershell
ssh root@<IP_VPS> "grep ^UI_ACCESS_TOKEN= /opt/ai-platform/.env"
```

## Étape 3 — Récupérer l'archive propre, pousser sur GitHub public & lancer le build `v0.8.0`

```powershell
$VpsIp      = "<IP_VPS>"
$GithubRepo = "https://github.com/<TON_USER>/<TON_REPO>.git"
if (Test-Path "C:\Dev\nova-desktop") { Remove-Item -Recurse -Force "C:\Dev\nova-desktop" }
New-Item -ItemType Directory -Force -Path "C:\Dev\nova-desktop" | Out-Null
scp "root@${VpsIp}:/opt/ai-platform/nova-desktop-clean.tar.gz" "C:\Dev\nova-desktop-clean.tar.gz"
tar -xzf "C:\Dev\nova-desktop-clean.tar.gz" -C "C:\Dev\nova-desktop"
Remove-Item "C:\Dev\nova-desktop-clean.tar.gz"
Set-Location "C:\Dev\nova-desktop"
git init
git add .
git commit -m "feat: Nova Desktop v0.8.0"
git branch -M main
git remote add origin $GithubRepo
git push -u origin main
git tag v0.8.0
git push origin v0.8.0
```

Ouvre ensuite l'onglet **Releases** de ton dépôt GitHub et double-clique sur **`Nova_0.8.0_x64-setup.exe`** (installation utilisateur sans droits admin). Si une version signée précédente (`v0.5.1` / `v0.6.0` / `v0.7.0`) est déjà installée, ouvre simplement **Nova → ↻ MAJ** (ou **Paramètres → Vérifier les mises à jour**).

## Étape 4 (Optionnelle) — Activer les mises à jour automatiques signées Ed25519

Quand tu voudras activer l'auto-update signé (nécessite Rustup sur Windows) :
```powershell
cargo install tauri-cli --version "^2" --locked
cargo tauri signer generate -w "$env:USERPROFILE\.tauri\nova.key"
```
Ajoute dans GitHub (*Settings → Secrets and variables → Actions*) :
- **Secret** `TAURI_SIGNING_PRIVATE_KEY` = contenu de `%USERPROFILE%\.tauri\nova.key` *(ne jamais commiter)*
- **Secret** `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` = mot de passe (si défini)
- **Variable** `NOVA_UPDATER_PUBKEY` = contenu de `%USERPROFILE%\.tauri\nova.key.pub`

## Première connexion dans Nova Desktop
1. Choisis **Tunnel SSH intégré** : utilisateur `nova-tunnel`, hôte `<IP_VPS>`, port `22`.
2. Colle `UI_ACCESS_TOKEN` et clique sur **Tester & Connecter**.
3. Profil et token sont chiffrés dans **Windows Credential Manager** (`keyring`).

> **Note Windows SmartScreen** : lors du tout premier lancement manuel du `.exe` (sans certificat Authenticode payant), clique sur *Informations complémentaires → Exécuter quand même*.
