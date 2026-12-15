# Guía para agentes y colaboradores automáticos

- **Layout**: workspace Rust en `crates/*`; la app Tauri (`apps/desktop/src-tauri`)
  es un workspace aparte. Frontends en `apps/*` y `packages/ui` (pnpm).
- **Coordinador**: está en `Reborn288/reborn-coordinator` y usa por git, fijados a una
  etiqueta, los crates compartidos de aquí (`protocol`, `core`, `nzb`, `updater`,
  `testkit`, `worker`, …). Un cambio de protocolo debe seguir funcionando con
  coordinadores ya desplegados; los tests de aquí usan `reborn_testkit::coordinator_mock`.
- **Comprobar siempre**: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`, `cargo deny check`, `pnpm -r typecheck`.
- **Toolchain**: usa rustup (`~/.cargo/bin` delante en PATH); la versión se fija en
  `rust-toolchain.toml`.
- **Nunca**: credenciales reales, publicaciones reales en Usenet, despliegues,
  pushes o releases sin autorización expresa del usuario.
- **Releases de Reborn**: compila en el Mac del usuario los paquetes de macOS
  para Apple Silicon e Intel con `scripts/build-macos.sh`, desde un checkout
  limpio del commit que se va a etiquetar y con la clave pública de actualización
  `REBORN_UPDATE_PUBKEY`. Encarga a GitHub Actions las compilaciones de Linux
  y Windows, en paralelo con la local. Incorpora al ensamblado los cuatro
  paquetes de macOS y sus sumas SHA-256. GitHub Actions hace la verificación
  del conjunto y la firma final del manifiesto con `REBORN_SIGNING_KEY`,
  que se queda en GitHub. Sigue el flujo de borrador y ensamblado descrito en
  `docs/deployment.md`.
- **Secretos**: tipo `reborn_core::Secret`; redacta texto libre con `reborn_core::redact`.
- **Red**: URLs de terceros siempre con `reborn_providers::net_guard` (SSRF).
- **Pruebas**: mocks de `crates/testkit`; prueba de memoria con
  `REBORN_MEM_TEST_GB=1 cargo test --release -p reborn-transfer --test memory -- --ignored`.
- **No borrar trabajo ya hecho**: un cambio no elimina, oculta ni desactiva funciones,
  textos, ajustes, endpoints o pruebas existentes (de cualquier autor) salvo que la tarea
  lo pida explícitamente y sea necesario; en ese caso se dice en el commit/PR qué se quita
  y por qué. Al fusionar o resolver conflictos se conservan ambos lados. Antes de abrir
  un PR, revisa `git diff main...HEAD` buscando líneas borradas que no tocaba borrar.
  Si cambias un comportamiento visible (ranking, horario, límites, conexiones…),
  compruébalo en la UI (`VITE_MOCK=1`) y añade o ajusta un test.
- **Estado del proyecto**: `docs/progress.md` (distingue implementado / simulado /
  validado real / pendiente / bloqueado). No marques nada como validado sin
  servicios reales.
