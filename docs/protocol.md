# Protocolo worker ⇄ coordinador (v1)

JSON sobre HTTPS, modelo *pull*: el worker inicia todas las peticiones (no se
abren puertos en casa de los colaboradores). Tipos en `crates/protocol`.

## Autenticación

- Registro: `POST /api/v1/worker/register` con un **token de incorporación**
  (un solo uso, caduca) → `worker_id` + `worker_token` (se muestra una vez).
- Resto: `Authorization: Bearer <worker_token>`.
- Operaciones de una asignación: además `assignment_id` + `lease_token`.

## Flujo

```
worker                                   coordinador
  │ POST /status {resting|quota_reached…}  │   (si no está disponible)
  │ POST /claim ──────────────────────────►│ BEGIN IMMEDIATE; elige trabajo; crea assignment
  │◄────── {assignment|null, recommended}  │
  │ (resuelve enlace en AllDebrid, publica)│
  │ POST /heartbeat {progress, resolved} ─►│ valida lease, renueva, detecta reutilización
  │◄────── {lease_expires_at, stop?}       │
  │ POST /complete {nzb, sha256…} ────────►│ valida NZB, guarda, catálogo (idempotente)
  │ POST /fail {error, retryable, ────────►│ retrying (quizá con demora) | failed
  │   retry_after_secs?}                  │
```

`stop`: `cancelled_by_admin`, `lease_lost`, `already_available`, `queue_paused`.
El worker deja de publicar inmediatamente al recibirlo, o cuando no puede
renovar el lease antes de su caducidad.

`GET /overview` (con el token del worker): cifras agregadas de la red para
mostrarlas al usuario — enlaces en cola y en curso, colaboradores activos,
archivos y bytes publicados hoy (UTC) y la versión recomendada del worker
(la fijada en el panel o, si no, la más nueva que se haya conectado). Nunca
incluye nombres, enlaces ni identificadores de otros workers. El worker la
consulta cada minuto; un coordinador antiguo sin este endpoint solo hace que
no se muestren esas cifras.

### Comunidad (D31)

`POST /profile {nick}` (con el token del worker): el apodo que este worker
muestra a los demás colaboradores. Lo elige el usuario (cualquiera, inventado
o no; p. ej. su usuario de Telegram sin `@`); `null` o vacío = anónimo. Sólo
letras, dígitos, `_`, `.` y `-`, hasta 32 caracteres
(`reborn_protocol::normalize_nick`); si no, 400. El worker lo envía al
contactar, cuando cambia y al unirse a otro coordinador.

`GET /community` (con el token del worker): lo que el Inicio de la app
enseña a todos los colaboradores — velocidad de subida de toda la red,
totales subidos, progreso del catálogo (trabajos subidos / en curso /
pendientes), colaboradores conectados con lo que suben (título = archivo
principal que informa el heartbeat), ranking por bytes subidos y últimas
subidas. Sólo muestra apodos: nunca nombres de equipo, ids, enlaces ni
cuentas. Los equipos con el mismo apodo (sin distinguir mayúsculas) cuentan
como una persona; los que no tienen apodo salen como anónimos y, en el
ranking, agrupados en una sola fila. Las entradas del que pregunta van
marcadas (`you`) y, si no está entre las 50 primeras del ranking, se añade la
suya al final. La app pagina esa lista en el cliente (10 por página). El coordinador lo calcula como mucho cada 15 s para todos (con
300 000 trabajos: ~60 ms y unos MB de RAM). El administrador puede apagarlo en
Ajustes (`enabled: false`, listas vacías); viene encendido. Un coordinador
antiguo responde 404 y la app simplemente no lo muestra. Consultar
`/community` o enviar `/profile` no cuenta como actividad (no actualiza
`last_seen`): una app abierta en el Inicio no hace parecer conectado a un
equipo que no está trabajando.

La velocidad de cada subida se mide entre heartbeats (`bytes_uploaded`, que
envían todas las versiones); deja de contar si no hay heartbeat en tres
intervalos. Desde D31 el heartbeat incluye `resolved` con los nombres de
archivo para cualquier enlace (antes sólo con `source_id`, es decir, magnets).

### Réplicas en Omicron (D39/D40)

- `POST /replica/poll` lleva `fingerprints`, la lista completa de huellas
  frescas, y `ready`, la capacidad disponible en ese momento. El worker
  anuncia únicamente la cuenta dedicada configurada en **Comprobador**.
  Cada huella tiene `account_id` (aleatorio, local), `measured_at` (Unix s), `high`
  (tres números o `null`, en orden `alt.binaries.boneless`,
  `alt.binaries.misc`, `alt.binaries.test`) y `known_highwinds`. Cada
  elemento de `ready` lleva `account_id` y `connections` (1–4). El protocolo
  de réplica carece de campos para el host, usuario, contraseña o nombre de
  la cuenta.
- Sin tarea, la respuesta lleva `next_poll_secs`: cuánto esperar antes de
  volver a preguntar (20–300 s). El coordinador lo calcula con lo próximo
  que vence (una tarea de re-comprobación o una primera comprobación);
  300 s si no hay nada o si el worker no tiene cuenta de Omicron; 60 s si su
  cuenta está ocupada subiendo. El worker añade ±10 % de variación. Con
  tarea, vuelve a preguntar en cuanto informa del resultado. Un worker
  cuenta como conectado hasta 420 s después de su última consulta.
  Coordinadores antiguos no envían el campo: el worker espera 60 s.
- La respuesta es `{ assignment: null }` o una asignación con `task_id`,
  `lease_token`, `lease_expires_at`, `account_id` y `segments`.
  `segments` es un array JSON comprimido con zstd y codificado con
  base64url sin relleno. Cada elemento contiene el índice `i`, el
  Message-ID `id` y, para los `BODY` de la muestra, `b` con archivo
  `f`, parte `p`, total de partes `t` y tamaño NZB `n`. Los
  reintentos y las auditorías conservan el índice de la tarea original.
- `POST /replica/report` devuelve `task_id`, `lease_token` y `result`
  (índices `missing`, muestras `samples` con estado `ok`, `missing`
  o `corrupt`, y `elapsed_ms`). `result: null` devuelve la tarea a
  la cola, por ejemplo cuando una transferencia necesita la cuenta. Las
  tareas caducan a los 150 s y se pueden reasignar. Los resultados aceptados
  son idempotentes para el mismo worker y token.
- Las asignaciones de transferencia incluyen `replica_generation` (cero
  por defecto). Un valor positivo identifica una republicación por pérdida
  de réplica y separa su checkpoint del original. Se sigue aceptando el
  antiguo campo `verification` en `/complete`, sin efecto. Los workers
  nuevos anuncian `supports_replica_generation` en `/claim`. Los antiguos
  pueden completar transferencias sin llamar a las rutas de réplica. Si
  ya tuvieron asignada una publicación, sólo los que anuncian esa
  capacidad podrán recibir su reparación.

## Estados de un trabajo

`pending → assigned → running → completed` (o `reused`), con `retrying` tras
fallos recuperables o leases caducados, `failed` al agotar intentos y
`cancelled` por el administrador. Estados reservados para fases posteriores:
`resolving`, `searching`, `awaiting_verification`, `paused`.

`retry_after_secs` (opcional en `/fail`, workers antiguos no lo envían): el
worker lo pide cuando el enlace está confirmadamente caído (p. ej.
`LINK_DOWN` confirmado por `link/unlock`). El coordinador guarda `not_before`
y no reasigna el trabajo hasta que pase (máximo 7 días, valor recortado si un
worker pide más). Un enlace «no disponible» falla el trabajo a partir del
segundo intento: un enlace muerto informado dos veces con horas de diferencia
está muerto. El reintento manual del administrador borra la demora.

## Garantías

- Índice único parcial: como mucho una asignación `active` por trabajo.
- Un lease caducado o cancelado no puede renovar, completar ni fallar.
- `complete` es idempotente para la misma asignación.
- Límites recomendados: el worker aplica `min(local, recomendado)`.

## Errores

`{"error": "...", "code": "unauthorized|lease_invalid|invalid|not_found|internal|csrf|locked"}`
con 401/409/400/404/500/403/429.

## API pública Newznab (`GET /api`)

API abierta y de solo lectura sobre el catálogo publicado, compatible con
Newznab para que herramientas de Usenet y addons de reproductores busquen NZB
por TMDB. **No usa clave**: el parámetro `apikey` se acepta y se ignora.
Límite: `PUBLIC_API_PER_MINUTE` (120) peticiones por minuto e IP, búsquedas y
descargas juntas (después, `429` con `Retry-After: 60`); detrás de Caddy la IP
sale de `X-Forwarded-For` con `REBORN_TRUST_PROXY=true`. Respuestas con
`Access-Control-Allow-Origin: *`.

| Función | Parámetros | Devuelve |
|---|---|---|
| `t=caps` | — | capacidades y categorías |
| `t=movie` | `tmdbid`, `q` | películas |
| `t=tvsearch` | `tmdbid`, `season` (`2` o `S02`), `ep` (`8` o `E08`), `q` | episodios; sin `ep`, la temporada; sin `season`, la serie |
| `t=search` | `q` | películas y series; sin `q`, lo último publicado |
| `t=get` | `id` | el NZB (`application/x-nzb`) |

Comunes: `cat` (lista separada por comas), `limit` (máx. 100) y `offset`.
`q` busca dentro del título (de TMDB o, si TMDB no lo conoce, del catálogo;
sin distinguir mayúsculas). Una búsqueda
que solo usa identificadores que no indexamos (`imdbid`, `tvdbid`…) devuelve
cero resultados.

Categorías según la calidad: películas `2000` (`2030` SD, `2040` HD/720p/1080p,
`2045` 4K) y series `5000` (`5030`, `5040`, `5045`). Cada resultado lleva los
atributos `newznab:attr` `category`, `size`, `tmdbid`, `metasource`, `season`,
`episode`, `tvtitle` (nombre del episodio, si TMDB ya lo dio), `year`,
`language` (audio, códigos ISO 639-2 separados por comas; el `esp` del catálogo
se publica como `spa`) y `resolution` (calidad). El título se compone así:
`Nombre (Año) S02E08 1080p [spa,eng]`; sin ningún dato, `TMDB <id>`.

### Títulos que no están en TMDB (`metasource`)

Casi todo el catálogo usa ids de TMDB, pero algunos títulos (sobre todo
recopilaciones de series antiguas, p. ej. «Looney Tunes» o «Fantomas») llevan
un **id propio que no existe en TMDB**. Ese número puede coincidir con otro
título distinto de TMDB: **no lo busquéis allí**. Nombre, año, sinopsis y
portada vienen de nuestro catálogo y son los buenos.

| `metasource` | Significado |
|---|---|
| `tmdb` | `tmdbid` es un id de TMDB; se puede consultar TMDB. |
| `catalog` | `tmdbid` es un id propio; usad el título, el año y la temporada/episodio del resultado y no consultéis TMDB. |
| (ausente) | aún no hay datos de ese título. |

```xml
<title>Cálico Electrónico (2004) S01E06 HD [spa]</title>
<newznab:attr name="tmdbid" value="60712"/>
<newznab:attr name="metasource" value="catalog"/>
<newznab:attr name="season" value="S01"/>
<newznab:attr name="episode" value="E06"/>
<newznab:attr name="year" value="2004"/>
```

```xml
<newznab:attr name="tmdbid" value="1399"/>
<newznab:attr name="metasource" value="tmdb"/>
```

En resumen: **consultad TMDB solo si `metasource` (o `meta_source` en las
listas JSON) es `tmdb`.**

Con un comprobador de Omicron visto en las últimas 24 h, la búsqueda y
`t=get` sirven sólo NZB en estado `verified`. En ausencia de comprobadores
recientes, ambos sirven también NZB `complete`. La búsqueda exige metadatos
de TMDB y una entrada del catálogo que no esté marcada `unverified`.
Errores en formato
Newznab con HTTP 200: `<error code="200|201|202|300" description="..."/>`
(falta parámetro, parámetro incorrecto, función desconocida, no existe).

Ejemplos:

```
https://<coordinador>/api?t=tvsearch&tmdbid=1399&season=1&ep=1
https://<coordinador>/api?t=movie&tmdbid=603
```

## Listas públicas del catálogo (`GET /api/v1/public/catalog/{lista}`)

JSON abierto y de solo lectura para filas de clientes de streaming. Una entrada
por película o serie (no por NZB), con las mismas reglas de visibilidad que la
búsqueda Newznab. Comparte el límite de `PUBLIC_API_PER_MINUTE` por IP
(`429` con `Retry-After: 60`) y responde con `Access-Control-Allow-Origin: *`.

| Lista | Orden |
|---|---|
| `recent` | lo último añadido a Reborn (publicación más reciente de cualquiera de sus NZB) |
| `new` | estrenos: fecha de estreno de TMDB (películas) o fecha de emisión del episodio más reciente disponible (series); solo fechas hasta hoy, sin fecha no aparece |
| `popular` | descargas (`t=get`) de los últimos 7 días; solo títulos con alguna descarga |

Parámetros: `type=movie|series` (obligatorio; se acepta `tv`), `limit`
(20 por defecto, máx. 100) y `offset`. Respuesta:

```json
{"list": "recent", "type": "series", "offset": 0, "limit": 20, "total": 1,
 "items": [{"tmdbid": 137, "type": "series", "title": "…", "year": 2004,
            "overview": "…", "poster": "https://image.tmdb.org/t/p/w342/….jpg",
            "release_date": "2004-12-18", "added_at": 1764950400, "nzbs": 3,
            "season": 3, "episode": 1, "episode_name": "…", "air_date": "…",
            "grabs": 12, "meta_source": "tmdb"}]}
```

`season`, `episode`, `episode_name` y `air_date` solo van en series: el
episodio más reciente añadido (`recent`, `popular`) o emitido (`new`).
`grabs` solo va en `popular`. Los campos de TMDB son `null` hasta que el
coordinador los obtiene.

`meta_source` indica de dónde salen `title`, `year`, `overview`, `poster` y
`release_date`. Con `tmdb`, `tmdbid` es un id de TMDB. Con `catalog`, TMDB no
conoce ese id (es propio del catálogo, ver `metasource` arriba): mostrad esos
campos tal cual y no consultéis TMDB. Con `null`, aún no hay datos.

```json
{"tmdbid": 82442, "type": "series", "title": "La Taxista", "year": 2018,
 "poster": "https://image.tmdb.org/t/p/w342/zZZqTvwSTqXDxBr6oqCRashDYUN.jpg",
 "release_date": "2018-09-17", "meta_source": "tmdb", "…": "…"}
```

Descargas: se cuenta como mucho una por IP, NZB y día (la comprobación es en
memoria y no se guarda la IP); en la base solo hay recuentos diarios anónimos
por NZB (`nzb_grabs`, 30 días). Fechas: TMDB da `release_date` /
`first_air_date` y la fecha de emisión de cada episodio; lo cacheado antes de
guardar fechas se vuelve a pedir en segundo plano (`dated_at` vacío) sin
perder lo ya guardado si TMDB falla.
