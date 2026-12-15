# Despliegue

El coordinador (cola, catálogo, panel de administración) tiene su propio
repositorio y sus propias releases, sólo para Linux:
[Reborn288/reborn-coordinator](https://github.com/Reborn288/reborn-coordinator)
(guía en su `docs/deployment.md`). Aquí queda el despliegue de la herramienta.

## Worker sin escritorio (NAS/servidor)

La imagen `worker` usa `/usr/local/bin/reborn` como `ENTRYPOINT`, con el
usuario sin privilegios UID 65532, y es distroless: los comandos que siguen a
la imagen son argumentos de `reborn`; no añadas otro `reborn`. `REBORN_HOME`
ya apunta a `/data`, donde el volumen conserva `worker.json` y cualquier
`coordinator.token` generado durante el alta.

La imagen está publicada en Docker Hub para amd64 y arm64 como
`reborndocker/reborn-worker` (etiquetas `X.Y.Z`, `X.Y` y `latest` en cada
versión; `edge` y `sha-<commit>` en publicaciones manuales). Para usarla en vez
de compilarla, haz `docker pull reborndocker/reborn-worker:latest` y sustituye
`reborn-worker` por ese nombre en los comandos de abajo.
Hay una guía paso a paso con Docker Compose, pensada para compartir con
quien quiera colaborar: [Instalar un worker con Docker](worker-docker.md).

```sh
docker build -f deploy/Dockerfile --target worker -t reborn-worker .
docker volume create reborn-worker
```

Configura Usenet en el volumen si hace falta. El archivo montado debe poder
leerse por UID 65532. Ajusta la ruta y los datos del servidor:

```sh
docker run --rm -it -v reborn-worker:/data \
  --mount type=bind,src=/etc/reborn/usenet-password,dst=/run/secrets/usenet,readonly \
  -e REBORN_USENET_MAIN_PASSWORD_FILE=/run/secrets/usenet \
  reborn-worker setup usenet --host news.example.com --user USUARIO \
  --group alt.binaries.flowed
```

Para un worker nuevo, inicia el alta interactiva en el mismo volumen. Se pide
consentimiento y el token de alta de un solo uso que te dio el administrador.
Al no haber llavero, la CLI guarda la credencial emitida como
`/data/coordinator.token`, con permisos `0600` en Unix, e imprime su ruta y la
variable que hay que configurar. El archivo permanece en el volumen; no se
carga automáticamente, por eso el contenedor worker recibe la variable:

```sh
docker run --rm -it -v reborn-worker:/data \
  reborn-worker coordinator join https://coordinador.example --name mi-nas

docker run -d --name reborn-worker --restart unless-stopped \
  -v reborn-worker:/data \
  -e REBORN_COORDINATOR_TOKEN_FILE=/data/coordinator.token \
  --mount type=bind,src=/etc/reborn/usenet-password,dst=/run/secrets/usenet,readonly \
  -e REBORN_USENET_MAIN_PASSWORD_FILE=/run/secrets/usenet \
  reborn-worker
```

Si ya tienes una credencial de worker (`wkr_…`), no es el token de alta de un
solo uso. Móntala como secreto y pasa `REBORN_COORDINATOR_TOKEN_FILE` también
al comando `join`: éste verifica la credencial existente, no pide token de
alta y guarda `worker.json`. Para omitir además la pregunta de consentimiento,
añade `--i-consent`. Ejecuta luego el worker con el mismo montaje y variable;
no hace falta editar el JSON:

```sh
docker run --rm -it -v reborn-worker:/data \
  --mount type=bind,src=/etc/reborn/worker-token,dst=/run/secrets/coordinator,readonly \
  -e REBORN_COORDINATOR_TOKEN_FILE=/run/secrets/coordinator \
  reborn-worker coordinator join https://coordinador.example --name mi-nas --i-consent

docker run -d --name reborn-worker --restart unless-stopped \
  -v reborn-worker:/data \
  --mount type=bind,src=/etc/reborn/worker-token,dst=/run/secrets/coordinator,readonly \
  -e REBORN_COORDINATOR_TOKEN_FILE=/run/secrets/coordinator \
  --mount type=bind,src=/etc/reborn/usenet-password,dst=/run/secrets/usenet,readonly \
  -e REBORN_USENET_MAIN_PASSWORD_FILE=/run/secrets/usenet \
  reborn-worker
```

`worker.json` conserva la configuración no secreta en el volumen `/data`.
Monta de igual modo los archivos de AllDebrid u otras cuentas que necesites,
usando sus variables `REBORN_*_FILE`.

### Interfaz web opcional del worker

La imagen del worker incluye el frontend y conserva `worker` como comando
predeterminado. Para usar la interfaz, inicia el contenedor con `web` y
reutiliza el volumen y los secretos del worker. El ejemplo usa el token
generado por el alta interactiva en `/data/coordinator.token`. Si tienes un
token montado desde el host, conserva su montaje y cambia la variable a la
ruta correspondiente dentro del contenedor. Monta los secretos de las
cuentas y la contraseña de la interfaz con permisos de lectura para UID 65532.
Si el proxy HTTPS se ejecuta en el host:

```sh
docker run -d --name reborn-web -v reborn-worker:/data \
  -p 127.0.0.1:8484:8484 \
  --mount type=bind,src=/etc/reborn/web-password,dst=/run/secrets/web-password,readonly \
  -e REBORN_WEB_PASSWORD_FILE=/run/secrets/web-password \
  -e REBORN_COORDINATOR_TOKEN_FILE=/data/coordinator.token \
  reborn-worker web --listen 0.0.0.0:8484 \
  --allowed-host reborn.example.com --secure-cookie
```

Añade los montajes y variables `REBORN_*_FILE` de los perfiles del
contenedor. Configura el proxy para conservar el `Host` público y enviar
`X-Forwarded-Proto: https`. Para acceso por túnel SSH a un binario instalado
en el host, basta con el bind predeterminado. Consulta la
[guía de la CLI](cli-guide.md#interfaz-web) para systemd y el asistente.

> Estado: la imagen se construye en CI (`docker.yml`) y la publicada
> (`reborndocker/reborn-worker`) se ha probado en amd64 y arm64 sin alta; falta
> probarla contra un coordinador real.

## Binarios para una versión (release)

Todos los paquetes de una release se compilan desde el mismo commit:

- **Linux (x64 y ARM64)**: CLI (`reborn-cli_<versión>_linux-{x64,arm64}.tar.gz`)
  y app de escritorio (`reborn-desktop_<versión>_linux-{x64,arm64}.{AppImage,deb}`).
- **Windows (x64)**: CLI (`reborn-cli_<versión>_windows-x64.zip`)
  e instalador NSIS (`reborn-desktop_<versión>_windows-x64-setup.exe`).
- **macOS (Apple Silicon e Intel cruzado)**: `scripts/build-macos.sh` se ejecuta
  en el Mac y genera `reborn-cli_<versión>_macos-{arm64,x64}.tar.gz`,
  `reborn-desktop_<versión>_macos-{arm64,x64}.dmg` y `SHA256SUMS-macos.txt`.
  `--skip-desktop` compila sólo la CLI y `--out <dir>` cambia el directorio de salida.

Al subir la etiqueta `v<versión>`, *Build artifacts* (`.github/workflows/build.yml`)
compila Linux y Windows. Desde un checkout limpio de esa etiqueta en el Mac,
exporta la misma clave pública `REBORN_UPDATE_PUBKEY` de GitHub y compila en
paralelo. Si el push de la etiqueta no inicia la compilación, lánzala con
`gh workflow run build.yml --ref "$tag"` tras definir `tag` como en el ejemplo.

```bash
tag=v0.1.34                        # Sustituir por la etiqueta de la release
version=${tag#v}
macos_commit=$(git rev-parse "refs/tags/$tag^{commit}")
test "$(git rev-parse HEAD)" = "$macos_commit" || exit 1
bash scripts/build-macos.sh

macos_dir="dist/release-$version"
gh release create "$tag" --verify-tag --draft --generate-notes \
  "$macos_dir"/reborn-cli_"${version}"_macos-{arm64,x64}.tar.gz \
  "$macos_dir"/reborn-desktop_"${version}"_macos-{arm64,x64}.dmg
```

Cuando *Build artifacts* termine correctamente, toma el ID de esa ejecución en
la pestaña Actions. Lanza *Assemble release* (`.github/workflows/release.yml`)
sobre la misma etiqueta:

```bash
build_run_id=123456789             # Sustituir por el ID de Build artifacts
gh workflow run release.yml --ref "$tag" \
  -f build_run_id="$build_run_id" \
  -f macos_commit="$macos_commit" \
  -F macos_checksums=@"$macos_dir/SHA256SUMS-macos.txt" \
  -f publish=true
```

Omite `publish=true` para generar `release-bundle` y mantener el borrador.
Para reintentar el ensamblado o la publicación, reutiliza el ID de compilación
y las sumas del Mac. Si tienes que corregir los paquetes de macOS, actualiza
los cuatro archivos del borrador con `gh release upload --clobber` y proporciona las
sumas nuevas.

Todos los artefactos de la CLI incluyen `reborn web`: compilan `apps/desktop/dist`
antes de construir los binarios con `--features reborn-cli/web`.
La app de escritorio incluye en todas las plataformas la `libmediainfo` 22.12
oficial de MediaArea (BSD-2) para el renombrador multimedia:
`scripts/fetch-mediainfo.sh` la descarga comprobando su SHA-256 y `tauri build
--config src-tauri/tauri.mediainfo.conf.json` la empaqueta en `mediainfo/` junto
a su licencia. No se guarda en el repositorio.

El job `release-manifest` ejecuta `scripts/assemble-release.py`, que:

1. Verifica que `Cargo.toml`, `apps/desktop/src-tauri/Cargo.toml`,
   `apps/desktop/src-tauri/tauri.conf.json` y el binario compilado (`reborn --version`)
   coinciden en versión, y en ejecuciones con etiqueta `v*` exige que la etiqueta
   coincida con esa versión.
2. Comprueba las cuatro sumas SHA-256 generadas en el Mac, exige todos los
   destinos y formatos, restringe la selección de instaladores al producto `reborn` e
   inspecciona los AppImage de Linux con `unsquashfs` (sin ejecutarlos) y los
   `.deb` con `dpkg-deb` para confirmar que contienen `usr/bin/reborn-desktop` y
   `libmediainfo.so.0` (y nunca herramientas auxiliares como `linuxdeploy`).
3. Ensambla en `release-bundle` los 12 paquetes e instaladores versionados,
   `latest.json` y `SHA256SUMS.txt`. El manifiesto firma ocho destinos de
   actualización, incluidos los dos paquetes de la CLI para macOS. El escritorio
   de macOS se actualiza descargando el DMG.

Antes de publicar, el workflow confirma que las sumas de los 14 archivos del
borrador en GitHub coinciden con las del paquete verificado.

Tras publicar la release, la misma ejecución llama a *Docker image* para
publicar el worker en Docker Hub para amd64 y arm64. Una versión estable
actualiza las etiquetas `X.Y.Z`, `X.Y` y `latest`. Si falla esa fase,
reintenta los jobs fallidos de la misma ejecución.

### Firmas Ed25519 del auto-updater y firma de sistema

- **Ed25519 (`latest.json`)**: el workflow admite los secretos de repositorio
  `REBORN_UPDATE_PUBKEY` (clave pública hex de 32 bytes embebida en compilación)
  y `REBORN_SIGNING_KEY` (clave privada PKCS#8 hex usada sólo en el paso de
  ensamblado para firmar los ocho destinos con `reborn update sign`; genera
  un par con `reborn update keygen`). El workflow de release requiere la clave
  privada en GitHub Actions para firmar el manifiesto.
- **Firma de código**: macOS y Windows muestran avisos de editor no verificado
  porque los instaladores carecen de firma de sistema (Apple Developer o Authenticode).
