# Guía de uso desde consola (CLI `reborn`)

Para quien usa reborn en un servidor, un NAS o desde la terminal. La
[guía de usuario](user-guide.md) describe las pantallas que comparten la
app de escritorio y el navegador.

> Úsalo sólo con contenido que tengas derecho a descargar y redistribuir.

## 1. Instalación

Descarga `reborn-cli_<versión>_<sistema>.tar.gz` de la release, comprueba la
suma en `SHA256SUMS.txt` y deja el binario `reborn` en tu `PATH`:

```sh
tar xzf reborn-cli_*_linux-x64.tar.gz
sudo install reborn /usr/local/bin/
reborn --version
```

`reborn --help` y `reborn <comando> --help` listan todas las opciones.

## 2. Configuración inicial

Las claves **nunca** se pasan como argumentos (quedarían en el historial):
la CLI las pide sin mostrarlas y las guarda en el llavero del sistema.

```sh
reborn setup alldebrid
reborn setup usenet --host news.example.com --user USUARIO
reborn check
```

Opciones útiles de `setup usenet`:

| Opción | Por defecto | Para qué |
|---|---|---|
| `--port` | `563` | Puerto (TLS) |
| `--group` | `alt.binaries.flowed` | Grupo en el que puedes publicar |
| `--connections` | `8` | Conexiones que permite tu cuenta |
| `--usage-percent` | `75` | Parte de esas conexiones que usará reborn |
| `--name` | `main` | Nombre del perfil (puedes tener varios) |

`reborn check` comprueba AllDebrid y Usenet **sin publicar nada** e indica si
el servidor permite publicar.

### Servidores sin llavero (NAS, Docker, SSH sin sesión gráfica)

Si no hay llavero, da las claves por variables de entorno. Mejor la variante
`_FILE`, que apunta a un archivo legible sólo por ti (`chmod 600`):

| Variable | Contenido |
|---|---|
| `REBORN_ALLDEBRID_API_KEY[_FILE]` | Clave de AllDebrid |
| `REBORN_USENET_MAIN_PASSWORD[_FILE]` | Contraseña Usenet del perfil `main` (`REBORN_USENET_<PERFIL>_PASSWORD`) |
| `REBORN_COORDINATOR_TOKEN[_FILE]` | Token de worker del coordinador |
| `REBORN_HOME` | Carpeta para `worker.json` y los datos (por defecto, la del sistema) |
| `REBORN_LOG` | Nivel de log, p. ej. `info` o `reborn=debug` |
| `REBORN_TLS_KEEP_AES` | `1` para seguir ofreciendo AES-GCM en TLS 1.3 en CPU sin AES por hardware (p. ej. Raspberry Pi 4), si un servidor de descarga no admite ChaCha20-Poly1305 |

`reborn status` muestra dónde está la configuración, qué almacén de secretos
se usa (sin mostrarlos) y si ahora mismo se puede trabajar.

## 3. Uso independiente: transferir un enlace

```sh
reborn transfer "https://hoster.example/archivo"
reborn transfer ENLACE1 ENLACE2 --out ~/nzb
```

Genera un `.nzb` y un **manifiesto privado** (`.manifest.json`) con los nombres
originales y su SHA-256. Los archivos se publican siempre con nombres
aleatorios. **No compartas el manifiesto.**

Opciones de `transfer`:

| Opción | Ejemplo | Para qué |
|---|---|---|
| `--max-download` / `--max-upload` | `"10 MB/s"`, `"80 Mbps"` | Límite sólo para esta transferencia |
| `--out` | `~/nzb` | Carpeta del NZB y el manifiesto |
| `--attempts` | `5` | Reanudaciones automáticas tras errores de red |
| `--par2` | `5` | % de redundancia PAR2 (`0` = sin PAR2) |
| `--obfuscate` | `strong` / `standard` | Ocultación de cabeceras por artículo o por trabajo |
| `--no-sanitize-media` | | No limpiar los metadatos MKV |

Si se corta (Ctrl-C, red, reinicio), vuelve a lanzar el mismo comando:
continúa donde iba sin volver a publicar lo ya publicado.

Antes de transferir algo grande puedes diagnosticar el enlace sin publicar ni
escribir a disco:

```sh
reborn probe "https://hoster.example/archivo"          # primeros 512 MB
reborn probe "https://hoster.example/archivo" --full   # todo
```

## 4. Recuperar archivos

```sh
reborn download salida.nzb --out ./recuperado          # verifica CRC32 y SHA-256
reborn restore salida.manifest.json ./recuperado       # devuelve los nombres originales
```

`restore` también sirve tras descargar el NZB con otro cliente (SABnzbd,
NZBGet…). Con NZBGet y varios archivos del mismo tipo, desactiva
`RenameAfterUnpack` (ver [compatibilidad](compatibility.md)).

## 5. Colaborar con un coordinador

El administrador te da la dirección y un token de alta de un solo uso. El
comando explica qué implica colaborar, pide consentimiento y luego solicita
ese token sin mostrarlo:

```sh
reborn coordinator join https://coordinador.example --name mi-nas
reborn coordinator nick tu_apodo      # opcional; --clear para ser «Anónimo»
reborn worker                         # trabaja hasta Ctrl-C
```

En una instalación desatendida puedes añadir `--i-consent` para omitir la
pregunta de consentimiento; el token de alta se sigue solicitando. El
coordinador nunca recibe tus claves y sus límites sólo pueden reducir los
tuyos. Para dejarlo: `reborn coordinator leave`.

Si el coordinador cambia de dirección (otro dominio), no hace falta darse de
alta otra vez: `reborn coordinator url https://nueva-direccion.example`
comprueba que la dirección nueva acepta tu token y la guarda, sin tocar el
token. Con Docker: `docker compose run --rm worker coordinator url https://…`
y reinicia el contenedor.

### Alta sin llavero del sistema

Si la CLI no tiene un llavero seguro disponible, al completar el alta guarda
el token nuevo del worker en `coordinator.token`, junto a `worker.json`, con
permisos `0600` en Unix. La salida indica la ruta y la variable
`REBORN_COORDINATOR_TOKEN_FILE` que debes configurar para iniciar el worker.
La CLI no vuelve a buscar ni cargar ese archivo automáticamente: configura la
variable de forma explícita. El archivo permanece en disco aunque luego uses
otra forma de cargar el secreto.

```sh
REBORN_COORDINATOR_TOKEN_FILE=/ruta/al/coordinator.token reborn worker
```

Si ya existe ese archivo, `join` termina antes de registrarse para evitar
reemplazarlo por accidente. Añade `--force` sólo si quieres reemplazar el
archivo de salida con el token del worker recién registrado.

Si ya tienes una credencial de worker (`wkr_…`), no uses el token de alta de
un solo uso. Pasa la credencial existente por `REBORN_COORDINATOR_TOKEN` o,
preferiblemente, por `REBORN_COORDINATOR_TOKEN_FILE`; `join` valida esa
credencial con el coordinador, omite la solicitud de token de alta y guarda
la configuración de `worker.json`. Para una sesión no interactiva también
puedes indicar `--i-consent`. Usa la misma variable al ejecutar el worker; no
hace falta editar `worker.json`:

```sh
export REBORN_COORDINATOR_TOKEN_FILE=/ruta/al/secreto-del-worker
reborn coordinator join https://coordinador.example --name mi-nas --i-consent
reborn worker
```

### Dejarlo funcionando como servicio (Linux, systemd)

`/etc/systemd/system/reborn-worker.service`:

```ini
[Unit]
Description=reborn worker
After=network-online.target
Wants=network-online.target

[Service]
User=reborn
Environment=REBORN_HOME=/var/lib/reborn
Environment=REBORN_ALLDEBRID_API_KEY_FILE=/etc/reborn/alldebrid
Environment=REBORN_USENET_MAIN_PASSWORD_FILE=/etc/reborn/usenet
Environment=REBORN_COORDINATOR_TOKEN_FILE=/etc/reborn/coordinator
ExecStart=/usr/local/bin/reborn worker
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Haz `setup` y `coordinator join` antes, como el usuario `reborn` y con el
mismo `REBORN_HOME`. Después:

```sh
sudo systemctl enable --now reborn-worker
journalctl -u reborn-worker -f
```

Con Docker, ver «Worker sin escritorio» en [despliegue](deployment.md).

### Interfaz web

```sh
reborn web
```

Abre `http://127.0.0.1:8484/`. El asistente configura las cuentas y la
colaboración. Desde Inicio puedes ver transferencias, pausar, reanudar y abrir
Ajustes. El mismo proceso recoge los trabajos del coordinador, así que usa
`reborn web` en lugar de `reborn worker` para ese perfil. Ctrl-C o SIGTERM
detienen el proceso de forma ordenada y conservan los checkpoints.

En un NAS, puedes acceder desde tu equipo por SSH y abrir la misma URL:

```sh
ssh -L 8484:localhost:8484 mi-nas
```

Para exigir contraseña, indica en el servicio
`REBORN_WEB_PASSWORD_FILE=/etc/reborn/web-password` o usa
`--password-file /etc/reborn/web-password`. El archivo debe ser legible
por la cuenta del servicio. Fuera de loopback, la contraseña es obligatoria.
Para acceso por red, coloca un proxy inverso HTTPS delante y autoriza el
host que verá el navegador:

```sh
reborn web --listen 0.0.0.0:8484 --allowed-host reborn.example.com \
  --password-file /etc/reborn/web-password --secure-cookie
```

Protege el puerto HTTP del backend con el cortafuegos o haz que escuche sólo
en loopback si el proxy está en el mismo host. El proxy debe preservar
`Host`, reenviar `Origin` y fijar `X-Forwarded-Proto: https`.

Sin llavero, el asistente indica las variables `REBORN_*_FILE` que debe
leer el proceso. Usa el nombre del perfil mostrado para la contraseña Usenet
(por ejemplo, `REBORN_USENET_DESTINO_PASSWORD_FILE`). Para colaborar,
`REBORN_COORDINATOR_TOKEN_FILE` debe contener el token de un worker ya
registrado en ese coordinador. Si sólo tienes un token de alta, ejecuta
`reborn coordinator join` primero y arranca `reborn web` con el mismo
`REBORN_HOME` y la ruta de `coordinator.token` en la variable.
«Volver a comprobar» vuelve a leer los archivos configurados. Reinicia el
servicio si cambias sus variables de entorno.

Para systemd, usa la unidad de arriba con
`ExecStart=/usr/local/bin/reborn web` y las variables de los perfiles
configurados. Abre el asistente por SSH para completar la configuración.

En una compilación local, genera primero el frontend:

```sh
pnpm --filter @reborn/desktop build
cargo build -p reborn-cli --features web
```

## 6. Límites, descansos y horarios

Velocidad y memoria, al momento:

```sh
reborn limits --download "20 MB/s" --upload "100 Mbps" --buffer "64 MiB"
```

`MB/s` son bytes (1 MB = 1 000 000 B); `Mbps` son bits (100 Mbps = 12,5 MB/s).
`unlimited` = sin límite.

Horario, días, cuotas diarias, tope total y descansos se pueden configurar tanto desde la interfaz (`reborn web` → Ajustes → «Horario y límites») como directamente desde la CLI con `reborn schedule`:

```sh
# Ver reglas actuales, contadores y disponibilidad
reborn schedule

# Sólo de 01:00 a 08:00 entre semana, máx. 200 GB/día y 15 min de descanso cada 50 GB
reborn schedule set \
  --window 01:00-08:00 \
  --days mon,tue,wed,thu,fri \
  --timezone Europe/Madrid \
  --daily-upload "200 GB" \
  --break-after-bytes "50 GB" \
  --break-minutes 15

# Fijar un tope total de subida y reiniciar el contador al alcanzarlo
reborn schedule set --stop-after-upload "2 TB"
reborn schedule reset-cap

# Saltar un descanso en curso o limpiar todas las reglas
reborn schedule skip-break
reborn schedule clear
```

Para quitar un límite concreto sin borrar el resto pasa `none` (o `0` en los campos de minutos), o usa `--clear-windows`, `--clear-days` y `--clear-timezone`. También siguen pudiendo editarse directamente en el bloque `schedule` de `worker.json` (ruta en `reborn status`). Los tamaños en JSON van en bytes:

```json
"schedule": {
  "allowed_windows": [{ "start": "01:00:00", "end": "08:00:00" }],
  "allowed_days": ["mon", "tue", "wed", "thu", "fri"],
  "timezone": "Europe/Madrid",
  "daily_upload_limit": 200000000000,
  "break_after_bytes": 50000000000,
  "break_minutes": 15
}
```

Otros campos: `break_after_job_minutes`, `break_after_active_minutes`,
`max_active_minutes_per_day`, `daily_download_limit` y `stop_after_upload`
(tope total de subida que no se reinicia a medianoche: al alcanzarlo el worker
se para hasta que reinicies el contador desde la interfaz o subas el tope;
`reborn status` lo muestra como `upload_cap_reached`). Reinicia el worker
después de editar. Son preferencias tuyas: no garantizan que un proveedor no
restrinja tu cuenta.

## 7. Otros comandos

| Comando | Qué hace |
|---|---|
| `reborn obfuscate entrada.mkv --out salida.mkv` | Limpia metadatos MKV/WebM sin recodificar (`--random-name` para nombre aleatorio) |
| `reborn status` | Configuración (sin secretos) y disponibilidad |

## 8. Problemas frecuentes

| Mensaje | Qué hacer |
|---|---|
| `AUTH_BAD_APIKEY` | Revisa o regenera la clave de AllDebrid y repite `reborn setup alldebrid` |
| `AUTH_BLOCKED` | Confirma la nueva ubicación desde el correo de AllDebrid |
| `NO_SERVER` | AllDebrid no permite usarse desde servidores/VPN: usa otra IP |
| «posting not permitted» | Tu cuenta Usenet no permite publicar |
| «No secure keyring is available» | Usa las variables `REBORN_*_FILE` (apartado 2) |
| «source content changed» | El archivo cambió en origen; se reinicia de forma controlada |

Para más detalle al informar de un fallo: `REBORN_LOG=debug reborn …`. Los
mensajes ocultan claves y tokens, pero revísalos antes de compartirlos.
