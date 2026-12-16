# Estado del proyecto

Última actualización: 2026-12-16.

Leyenda: **Implementado** · **Simulado** (probado con mocks) · **Validado real**
(probado con servicios reales) · **Pendiente** · **Bloqueado**.

> **Rescate quirúrgico de segmentos NZB (`reborn rescue`, 2026-12-16)** —
> **Implementado** / **Simulado** (no validado real): nuevo módulo
> `reborn_transfer::rescue` y subcomando CLI `reborn rescue <rutas...> --from
> <perfil> --to <perfil>` para reparar NZBs incompletos por pérdidas puntuales
> de propagación entre backbones. Comprueba disponibilidad con `STAT` en
> pipeline en destino, confirma faltantes en origen, descarga solo esos cuerpos,
> valida yEnc/CRC32, republica conservando el `Message-ID` original (reconstruyendo
> `From`/`Subject` desde el NZB) y verifica con `STAT` posterior que el destino
> conserva el `Message-ID`. Incluye `--dry-run`, tope `--max-segments`, recorte
> de `--connections` al límite de los perfiles, tolerancia a fallos por fichero
> en lotes y código de salida distinto de 0 si algún NZB queda incompleto o
> falla. Probado con servidores `MockNntp` (`reborn-transfer --test rescue`,
> `reborn-cli --test rescue`); **pendiente** validarlo contra proveedores
> Usenet reales.

> **Rendimiento en ARM sin AES: PAR2 por lotes y ChaCha20 (D42, D43,
> 2026-12-08)** — **Validado real** en una Raspberry Pi 4B (4× Cortex-A72 sin
> extensiones criptográficas): un perfil con `perf` mostró el 42-56 % de la CPU
> del sistema en el bucle GF(2^16) de PAR2, limitado por memoria, y ~12 % en
> AES-GCM por software. El codificador PAR2 aplica ahora las entradas por lotes
> y las conexiones de datos (NNTP y descarga) dejan de ofrecer AES-GCM en
> TLS 1.3 cuando no hay AES por hardware; NNTP reintenta con la lista completa
> si el servidor no admite ChaCha20-Poly1305 (**Simulado** con el servidor de
> pruebas) y `REBORN_TLS_KEEP_AES=1` lo desactiva. `cargo run --release -p reborn-par2 --example par2_bench` (1,5 GiB,
> 57 slices de recuperación, reloj real del codificador): ~14 → 28-49 MiB/s en
> la Pi (con el worker en marcha, medida ruidosa), 131 → 149 MiB/s en un
> Neoverse-N1 de 2 núcleos y 199 → 550 MiB/s en un i7-9750H (AVX2, 8 hilos),
> con huella de salida idéntica en aarch64 y x86_64. La subida real de la Pi
> pasó de ~100-145 Mbps a ~230-255 Mbps sostenidos. Las `.par2` generadas se verifican y
> reparan con `par2cmdline` 0.8.1 (test de interoperabilidad y fichero de
> 400 MB con `REBORN_PAR2_REAL_FILE`). **Pendiente**: reintento automático
> también en los clientes HTTP de descarga.

> **Coordinador en su propio repositorio (2026-12-06)** — **Validado real**:
> `crates/coordinator` y `apps/admin` viven en `Reborn288/reborn-coordinator`
> (público), que usa por git los crates compartidos de aquí fijados a una
> etiqueta (`v0.1.20`) y compila y publica sólo para Linux (x86_64 y aarch64).
> Su `v0.1.22` es la primera release firmada (Ed25519, clave pública embebida)
> y es la que corre en la VPS; el catálogo del panel vuelve a mostrar las
> películas. Las pruebas de extremo a extremo del worker contra el coordinador
> real se mueven allí; las de la CLI usan `reborn_testkit::coordinator_mock`.
> Las releases de la herramienta dejan de incluir el coordinador.
> **Pendiente**: ver una autoactualización firmada real del coordinador (de la
> `v0.1.22` a la siguiente) y la primera release de la herramienta tras la
> separación. Un cambio de protocolo aquí exige subir la etiqueta en
> reborn-coordinator y publicar allí.

> **Estado del comprobador en el panel (2026-12-06)** — **Implementado**: el
> panel del colaborador muestra en verde «Comprobando enlaces» cuando hay una
> cuenta de descarga en el comprobador con contraseña guardada y en rojo si
> falta; al pulsarlo se abre la pestaña Comprobador, que avisa de que ahí va
> una cuenta de descarga y no la de VIPerNews (subida). Revisado en la UI con
> `VITE_MOCK=1`; sin probar en la app de escritorio real.

> **Resumen horario en Telegram (D41, 2026-12-05)** — **Simulado**: el
> coordinador envía cada hora en punto a un tema de un grupo el número de
> contenidos, los TB subidos y el top 3 del ranking, con ganancias de la
> última hora. Configurable en **Ajustes → Avisos y copias** (grupo, tema y botón
> «Enviar ahora»). Probado con un Telegram simulado; **pendiente** validarlo
> con el bot y el grupo reales.

> **Alta del worker sin llavero (2026-12-04)** — **Implementado**:
> `coordinator join` guarda la credencial emitida en `coordinator.token` y la
> configuración en `worker.json`. También verifica credenciales de worker
> existentes con `REBORN_COORDINATOR_TOKEN[_FILE]`. Probado con servicios
> locales y mocks. La guía de despliegue incluye ambos flujos para Docker.

> **Varias cuentas Usenet y detección de spool (D39, 2026-12-04)** — **Simulado**.
>
> - Hasta cinco cuentas por equipo con rol de subida, descarga o ambos. Las
>   cuentas de subida publican a la vez. Un trabajo NZB usa la primera cuenta
>   de descarga o la principal de subida. Los trabajos terminan al confirmar
>   la publicación de sus segmentos. En **Ajustes**, cada cuenta se puede
>   desactivar y reactivar conservando su configuración y sus credenciales.
>   El interruptor de la fila guarda ese cambio al instante.
>   Al final de Ajustes, el selector **Comprobador** permite elegir una cuenta
>   activa de descarga o de ambos roles para comprobar Omicron en segundo plano.
>   La selección y la desactivación del comprobador se guardan al instante.
>   Sigue admitiéndose una cuenta de lectura dedicada ya configurada o creada
>   con `setup usenet --role checker` en la CLI.
> - El worker toma la huella de esa cuenta al guardarla y al iniciar si falta
>   una medida fresca. Actualiza la medida a diario. El coordinador recibe los
>   números de artículo, la fecha, un indicador Highwinds y un identificador
>   aleatorio por cuenta. El dominio y el nombre de usuario quedan en el equipo.
> - **`GROUP` medido con servidores reales** en el mismo momento, según
>   las mediciones de referencia aportadas. Los números
>   corresponden a Tweaknews (`newshosting.tweaknews.eu`), Newshosting y
>   Easynews, respectivamente.
>
> | Grupo | Tweaknews | Newshosting | Easynews |
> |---|---:|---:|---:|
> | `alt.binaries.boneless` | …36851580 | …36851580 | …36851581 |
> | `alt.binaries.misc` | …62518494377 | …62518494376 | …62518494378 |
> | `alt.binaries.test` | …28467488505 | …28467488505 | …28467488507 |
>
> - **`STAT` medido con servidores reales** (40 000 artículos por prueba),
>   en artículos/s. El tamaño de lote de producción es 500.
>
> | Proveedor | 1 conn, lote 200 | 1 conn, lote 1 000 | 4 conn, lote 200 | 4 conn, lote 500 | 4 conn, lote 1 000 | 10 conn |
> |---|---:|---:|---:|---:|---:|---:|
> | Easynews | 478 | 450 | 2 155 | 3 506 | 3 968 | 6 304 |
> | Newshosting | 51 | 136 | — | — | — | ~1 000 |

> **Validado real (AllDebrid, 2026-11-29)** — sin publicar nada en Usenet:
> - Autenticación con la API (`reborn check`): cuenta premium reconocida; error
>   `AUTH_BAD_APIKEY` con clave ficticia procesado correctamente.
> - Resolución de un enlace de hoster (1fichier) con nombre y tamaño (5,47 GB).
> - Descarga en streaming a memoria (`reborn probe`): 512 MB a ~29 MB/s y
>   100 MB a ~35 MB/s con un aumento de RSS de sólo 2–3 MB.
> - **HTTP Range real**: el servidor de descarga anuncia `Accept-Ranges` y ETag,
>   y reabrir a mitad devuelve exactamente los mismos bytes (reanudación posible).
>
> Pendiente de validación real: publicación NNTP (sin cuenta Usenet con
> permiso de publicación) y el ciclo completo AllDebrid → Usenet → NZB.

> **Rendimiento NNTP medido con servidor real (2026-11-30)** — `Engine` con
> origen en memoria publicando en `alt.binaries.test` (pruebas de 30 s, TLS):
> - 8 conexiones: ~371 Mbps con BBR y ~175 Mbps con CUBIC (igual que Nyuu
>   proporcionalmente).
> - Buffer de escritura de 256 KiB + artículo en una sola escritura (D34):
>   +47 % y +63 % por conexión con CUBIC, comparando ambas versiones a la vez.

> **Descarga de trabajos NZB en paralelo + reparto adaptativo (D35, 2026-12-01)** — **Simulado**:
> antes, ~1 MB/s reales por pedir los artículos de uno en uno. Banco simulado
> (`cargo test --release -p reborn-worker --test nzb_bench -- --ignored --nocapture`,
> 768 MiB, 50 conexiones), en MB/s:
>
> | Escenario | 20/80 fijo | 50/50 fijo | Adaptativo |
> |---|---|---|---|
> | Servidor lento por artículo | 11,4 | 25,8 | 26,1 |
> | Bajada limitada por conexión | 8,9 | 18,6 | 22,3 |
> | Latencia de red alta | 10,6 | 12,9 | 12,7 |
> | Subida lenta | 11,4 | 15,2 | 15,2 |
>
> **0.1.6 contra usenet.farm real (2026-12-01)**: arrancó a ~11,7 MB/s y se
> atascó a los 14 s. Al mover conexiones de subida a bajada se abrían las
> nuevas antes de cerrar las viejas y se superaba el límite de la cuenta: el
> servidor dejó de responder en esas conexiones (bytes sin ACK) y todos los
> lotes posteriores quedaron esperando. Corregido: cada conexión abierta,
> de cualquier lado, consume una ficha de un total igual a `max_connections`,
> las conexiones de bajada sobrantes se cierran en ≤ 250 ms y las de bajada
> tienen un tiempo de espera de 20 s. Test de regresión con un servidor que
> rechaza lo que supere el límite (falla sin el arreglo: pico 7 de 6).

> **Enlaces caídos: recomprobación con otras cuentas (2026-12-06)** — **Simulado**:
> el worker confirma `LINK_DOWN` con `link/unlock` y lo reporta como
> `SourceError::Unavailable`; en `/fail` pide `retry_after_secs` de 6 h y
> envía `source_account`, una huella anónima de su clave de AllDebrid (hash
> truncado, nunca la clave; también va en `/claim`). Los ids caducados de
> AllDebrid (`DELAYED_INVALID_ID`, `STREAM_INVALID_GEN_ID`) siguen con
> reintento inmediato. El coordinador guarda cada aviso por cuenta
> (`job_unavailable_reports`) y `jobs.not_before` (recortado a 7 días):
> - 1.ª cuenta que lo ve caído → se recomprueba a las 6 h con **otra** cuenta;
> - 2.ª cuenta distinta → última comprobación a las 24 h con una tercera;
> - 3.ª cuenta distinta → `failed` con «link unavailable: reported down by 3
>   different accounts».
>
> La misma cuenta no recibe ese enlace durante 48 h; después puede volver a
> probarlo (una red con una sola cuenta no se atasca; el límite de intentos
> lo cierra). Workers sin huella cuentan como una cuenta por worker. El
> reintento manual/bulk borra la demora y los avisos. Pruebas: almacén (tres
> cuentas, una sola cuenta, workers antiguos, huella mal formada, recorte,
> migración) y E2E del worker con el mock de AllDebrid.

> **Reanudar tras reiniciar (2026-12-06)** — **Simulado**: una parada limpia
> ya no devuelve el trabajo a la cola; al volver, el coordinador re-emite la
> asignación activa más antigua del worker con un token nuevo (el viejo queda
> invalidado) y el mismo intento, y el checkpoint local evita republicar
> artículos confirmados (test E2E con reinicio a mitad de fichero, sin
> duplicados).

> **Checkpoints acotados y RAM de PAR2 según la máquina (2026-12-06)** —
> **Simulado**: cada hora se eliminan los checkpoints de trabajos terminados
> y entregados con más de 6 h de inactividad, y cualquier checkpoint con más
> de 72 h sin cambios. Cada trabajo se borra en una sola transacción. SQLite
> recupera disco con `auto_vacuum=INCREMENTAL` (las bases existentes se
> convierten al abrirlas) y un checkpoint del WAL. El presupuesto automático
> de PAR2 usa 1/16 de la RAM entre 128 MiB y 1 GiB. Por debajo de 512 MiB el
> mínimo se reduce a un cuarto de la RAM, con un suelo de 1 MiB. El valor
> antiguo de 128 MiB guardado en la configuración activa el cálculo automático.

> **Benchmark del pipeline (2026-12-06)** — **Validado con NNTP real** en dos
> equipos con 26 y 14 conexiones fijas. Cada variante completó dos rondas
> de 8 GiB de datos sintéticos en un coordinador aislado. El mock de
> AllDebrid añadió 800 ms de latencia por petición y dos enlaces caídos por
> ronda. El caudal útil divide los bytes de origen por el tiempo de ambas
> rondas. La base `5dfcbc6` dio **64,6 MB/s** y el PR #21 `7381317` dio
> **94,1 MB/s** (+45,6 %). El pipeline `4caa3b7` dio **92,9 MB/s** (−1,2 %
> frente al PR #21). El pipeline hizo **4 intentos** sobre enlaces caídos frente a
> **17** en el PR #21, con los mismos 16 trabajos válidos completados. Las
> dos pasadas sitúan el caudal del pipeline cerca del PR #21. La confirmación
> de enlaces con cuentas reales de AllDebrid queda pendiente.

> **TMDB, panel renovado y rondas de reintento (2026-12-03)** — **Simulado**:
> - **TMDB en el coordinador** (`crates/coordinator/src/tmdb.rs`): clave v3 o
>   token v4 guardados como `Secret` desde Ajustes; título, año, sinopsis corta,
>   portada (`image.tmdb.org`, w342) y nombre de episodio. Caché en SQLite
>   (`tmdb_meta`, `tmdb_episode`; migración 6), una petición por id, ritmo
>   mínimo entre peticiones, reintentos ante 5xx/red y respeto de
>   `Retry-After` en 429; los fallos esperan con back-off y los «no
>   encontrado» 7 días. Se rellena en segundo plano (también lo ya importado).
>   Sin clave todo sigue funcionando sólo con el id. Pruebas contra un TMDB
>   falso (`crates/coordinator/tests/tmdb.rs`): sin clave no hay peticiones,
>   clave mala detiene la ronda, una petición por id, 500/429/404, portadas
>   inválidas descartadas y la clave nunca aparece en respuestas.
>   **Sin probar contra el TMDB real** (no hay clave en el entorno).
> - **Panel**: Inicio con 4 cifras (en cola, subiendo, publicados hoy,
>   colaboradores conectados) y actividad con portadas; Catálogo en tarjetas
>   con portada, series agrupadas por temporada y panel de detalle; Trabajos
>   con estados en lenguaje claro, portada y título, y barra de acciones al
>   seleccionar; Colaboradores como personas con su trabajo actual; Ajustes
>   agrupados; tema claro/oscuro con tokens `@theme`. Revisado en el navegador
>   integrado contra un coordinador local con datos de ejemplo.
> - **Rondas de reintento**: un enlace que falla ya no bloquea la cola; tras
>   agotar sus intentos queda marcado y, cuando no queda nada pendiente, se le
>   da otra ronda (máx. 3, separadas ≥ 30 min; migración 7, columna `rounds`).
>   `next_job` sólo sirve los reintentos cuando no quedan pendientes nuevos.
>   Pendiente: bajar los reintentos internos del worker
>   (`crates/worker/src/runner.rs`).

> **Validado real: AllDebrid → Vipernews → NZB (2026-12-03)** — CLI con `REBORN_HOME`
> aislado, cuenta de 40 conexiones al 75 % (30), grupo `alt.binaries.test`, archivo
> *Big Buck Bunny* (CC-BY, 276,13 MB) por un enlace de AllDebrid. `reborn check` confirmó
> autenticación y permiso de publicar. Subida a ~40 MB/s, 386 segmentos, 0 reintentos.
> `reborn download` reconstruyó el archivo desde Vipernews con el mismo SHA-256
> (`ae510058…7658`). El número de conexiones abiertas **no se midió desde fuera** (la
> subida duró ~7 s y el muestreo con `lsof` no las captó); el tope de 30 lo garantiza el
> código y sus tests.
>
> **Validado real en modo colaborar con la `.app` nueva (2026-12-03)**: alta de 3 pasos
> (AllDebrid → Vipernews 40 × 75 % → token de uploader) contra el coordinador desplegado,
> con la cola vaciada y sólo *Big Buck Bunny* importado. El worker arrancó solo, cogió el
> trabajo y publicó los 386 segmentos. Conexiones a Vipernews medidas desde fuera con
> `lsof` cada 0,5 s: subida escalonada 1 → 11 → 17 → 22 → 28 → 30 y **máximo 30**, nunca
> más. El NZB generado (identificadores nuevos) reconstruye el archivo con el mismo
> SHA-256 (`ae510058…7658`).
>
> **Puesta a punto para colaborar (2026-12-03)** — **Simulado** (mocks) salvo que se indique:
> - **Tope de conexiones estricto**: las reconexiones de descarga (`ConnPool::reconnect`,
>   `body_with_retries`) cierran la sesión vieja antes de abrir la nueva; con varios
>   trabajos a la vez el tope se reparte entre ellos.
> - **% de conexiones por cuenta** (`usage_percent`, 75 % por defecto, configurable en la
>   app y con `--usage-percent` en la CLI): 40 conexiones al 75 % → 30. Configs antiguas = 100 %.
> - **"Too many connections"** (400/481/482/502 con ese texto) ya no para el worker como si
>   fueran credenciales malas: espera y reintenta; si otras conexiones siguen publicando,
>   la que no cabe espera sin gastar intentos (test e2e con servidor limitado a 2).
> - Escritura del artículo con timeout por trozo (64 KiB) en vez de 60 s para todo: una
>   subida lenta ya no se confunde con una conexión muerta. Rechazos por duplicado con backoff.
> - Cabecera `Date:` (RFC 5536) en cada artículo. Arranque escalonado de las conexiones (100 ms).
> - **Reanudar un NZB sin releer desde 0**: `open(offset)` empieza en el segmento que contiene
>   el desplazamiento (comprobado con su offset yEnc). Errores de protocolo/códigos inesperados
>   ya no se reintentan como temporales. Artículo ausente a mitad de archivo = fallo permanente
>   sin reabrir (regresión 0.1.7: 26 relecturas en 8 min).
> - **Origen y destino separados**: `source` (AllDebrid | Usenet) y `source_usenet_profile`;
>   si origen y destino son la misma cuenta comparten conexiones (D35), si no, cada una usa
>   su tope. El worker anuncia al coordinador qué puede descargar (`supports_hoster_source`,
>   por defecto `true` para workers antiguos) y el coordinador no le da lo que no puede hacer.
> - **App de escritorio sólo para colaborar**: alta en 3 pasos (origen, destino, token de
>   uploader), pantalla única con estado + Pausar/Reanudar + velocidades + red, ajustes en
>   panel lateral, errores en lenguaje claro con botón para corregirlos, arranque automático
>   del worker y Pausar/Reanudar en la bandeja. Eliminados el modo independiente y las
>   pestañas Transferencias/NZB/Colaborar. Revisada en navegador con IPC simulado (claro/oscuro/estrecho);
>   **sin probar en la `.app` compilada**.

> **Ajustes, horario, topes y ranking (app del colaborador, 2026-12-04)** — **Simulado**
> (revisado en navegador con IPC simulado; sin probar con servicios reales):
> - Ajustes: Origen explica que solo cuenta la opción marcada; Destino muestra su tarjeta
>   Usenet fija; aviso con botón «Usar AllDebrid» si hay clave de AllDebrid guardada pero el
>   origen es Usenet; la clave de AllDebrid solo se guarda con AllDebrid marcado.
> - Sección «Horario y límites»: franjas horarias (pueden cruzar medianoche), días, máximo de
>   subida al día (`daily_upload_limit`) y tope total `stop_after_upload` (nuevo en el motor:
>   contador `uploaded_since_reset` en `usage.json` que no se reinicia a medianoche; estado
>   `upload_cap_reached`, que se anuncia al coordinador como `quota_reached`; se reanuda con
>   `reset_upload_cap` o subiendo el tope). Zona horaria del navegador si no hay otra
>   (en Docker el sistema suele ir en UTC). Los descansos siguen sin UI (solo `worker.json`).
>   El control va en el tick de 15 s del supervisor: un tope puede pasarse unos MB.
> - Inicio: motivo y hora de vuelta (fuera de horario, límite diario, descanso, tope total
>   con «Reiniciar y seguir»).
> - Ranking paginado en el cliente (10 por página sobre el top 50 que manda el coordinador,
>   «Ir a mi posición» y tu fila fija al final si estás por debajo del 50).
> - Todo aplica igual en `reborn web` (mismo frontend embebido y mismos comandos).

> **Pestaña «Peticiones» de la app de escritorio (2026-12-13)** — **Implementado; simulado**
> (sin servicios reales): la app habla con la web de peticiones (`reborn-requests`, servicio
> aparte) con el token de su worker. La web copia cada 5 min de la base del coordinador el id,
> nick y hash del token de los workers no revocados con nick (`deploy/export-workers.sh`), así
> que el coordinador no cambia.
> - Pestaña «Peticiones»: abiertas / en curso / hechas, filtro película/serie, búsqueda por
>   título, «Solo las mías»; «Me la quedo» (`in_progress`), «Soltar» (`approved`) y «Marcar
>   hecha». La que lleva otro no se puede tocar (409 `taken`). Portadas de TMDB (la CSP de la
>   app admite ahora `https://image.tmdb.org` en `img-src`).
> - «Subir»: los elementos identificados que responden a una petición abierta llevan la
>   etiqueta «Petición» y, al ponerlos en cola, la petición pasa a «En curso». Al terminar una
>   subida aceptada por el coordinador (o duplicada: ya está en Reborn), el worker avisa a la
>   web (`POST /api/uploads`, `crates/worker/src/requests.rs`, por `net_guard`): película o
>   episodio exacto se cierran; temporada/serie solo si Reborn la tiene completa. La web,
>   además, revisa cada 15 min las «En curso» contra Reborn.
> - Limitación: las series identificadas solo por TheTVDB (sin `tmdb_id`) no casan con
>   peticiones ni se avisan (la web usa ids de TMDB).
> - «Subidas» muestra la velocidad de cada subida en curso (media de los sondeos).
> - Pruebas: `requests::tests` (informe desde los metadatos, URLs inseguras rechazadas) y, en
>   `reborn-requests`, el test de subidores (token importado, en curso de otro, `/api/uploads`,
>   barrido). UI revisada con `VITE_MOCK=1`.

> **Pestaña «Subir» de la app de escritorio, MVP local (2026-12-07)** — **Validado real (película, TMDB)**:
> sube archivos del propio equipo a la cuenta de Usenet del usuario, sin origen (ni AllDebrid
> ni cuenta NZB), con los nombres normalizados del renombrador. Con un coordinador
> configurado, la app comprueba duplicados binarios antes de publicar y después entrega
> el NZB y el manifiesto con los metadatos TMDB/TheTVDB para registrar la subida como
> `unverified`.
> - Identificación: los mismos comandos del renombrador (`mr_*`) con `scope: "upload"` sobre
>   una segunda sesión (`Session::for_upload`) que nunca renombra en disco; un archivo que ya
>   tiene su nombre normalizado o cuyo nombre propuesto ya existe se puede subir igual.
>   `Session::upload_plan` da los nombres (los del renombrador, en su sitio) y las carpetas
>   lógicas (`[carpeta de la serie, carpeta de la temporada]` en series; ninguna en películas).
> - Subida: `WorkerContext::run_local` (`crates/worker/src/local_upload.rs`) con
>   `LocalFileSource` (`crates/providers/src/local.rs`, validadores tamaño + fecha de
>   modificación) sobre el mismo motor que el resto: nombres aleatorios, saneado de
>   contenedores, PAR2, checkpoints, comparte los huecos de transferencia, horario, cuotas,
>   topes y descansos (globales). La pausa es propia: la pausa manual de «Colaborar» no la
>   detiene (`Scheduler::availability_ignoring_pause`) y cada subida se pausa y reanuda
>   desde la lista (`LocalUploads::set_paused`, `up_pause`, persiste en `local_uploads.json`).
>   Colaborar y Subir no trabajan a la vez por decisión del usuario: reanudar una subida con
>   Colaborar en curso, o reanudar Colaborar con subidas en curso, avisa y pide confirmar
>   antes de pausar el otro (el menú de la bandeja reanuda Colaborar sin preguntar).
>   Los archivos y carpetas también se pueden arrastrar a la ventana.
>   Id estable por ruta + tamaño + fecha: añadir los mismos archivos reanuda sin repetir artículos.
>   Conserva `<título>.manifest.json` en la carpeta de salida (con ` [id corto]` si ese
>   nombre ya es de otro trabajo). Genera el NZB en memoria y lo envía al coordinador.
>   Si el coordinador no admite la entrega o falla, la app muestra un aviso y permite
>   copiar el XML mientras siga disponible en memoria.
> - La cola de `LocalService` persiste trabajos y estados en `local_uploads.json`.
>   Los interrumpidos se reanudan con sus checkpoints si los archivos conservan su
>   identidad, y los cancelados permanecen cancelados.
> - Ajustes globales (botón en la barra superior, en todas las pestañas): cuentas Usenet,
>   credenciales de AllDebrid, colaboración, claves de TMDB/TheTVDB (antes en el panel del renombrador, que se
>   queda sólo con sus opciones de renombrado), horario y general. Sin coordinador, la sección
>   de colaboración permite unirse con el token (`coordinator_join`); sin origen el worker no
>   arranca, así que unirse sólo inscribe el equipo y no recibe trabajos.
> - Elección de cuenta con desplegables: en «Subir», «Publicar con» elige una cuenta de subida
>   para ese envío (`LocalJob.account`, entra en el id) o todas. En la cabecera de «Colaborar», «Origen»
>   (AllDebrid, una cuenta Usenet de descarga como preferida, o ambos) y «Publicar con»
>   (ajuste nuevo `collaborate_upload_profile`; si esa cuenta ya no sube, se usan todas, y
>   las configuraciones antiguas sin el campo siguen igual). Al cambiar el origen, los
>   papeles inferidos de configuraciones antiguas se escriben explícitos para no alterarlos.
> - Pruebas: `local_files_to_nzb_named_after_the_title` y `local_upload_needs_an_upload_account`
>   (worker contra `MockNntp`: descarga y SHA-256, reanudación idempotente, cola),
>   `upload_session_proposes_names_without_renaming` (renombrador contra `metadata_mock`) y
>   las unitarias de `local.rs`/`local_upload.rs`. UI revisada con `VITE_MOCK=1`.
> - Pruebas añadidas: `local_uploads_have_their_own_pause` (la pausa de Colaborar no frena
>   Subir; la pausa propia sí) y etiquetas `tmdbid=`/`tvdbid=` sin corchetes en `parse.rs`.
> - **Validado real (2026-12-07)**: una película propia de 2,38 GB, identificada por
>   `tmdbid=` en el nombre con la clave real de TMDB y analizada con la libmediainfo incluida,
>   subida a una cuenta Usenet real desde la app (`tauri dev`) contra el coordinador de
>   producción. La comprobación de duplicados devolvió «única», la UI mostró «Enviado al
>   coordinador» y `catalog_files` la registra con `provenance=local_generated`,
>   `confidence=unverified`, `kind=movie` y `tmdb_id=438413`. En el worker sólo quedó el
>   manifiesto: ningún `.nzb` en disco.
> - **Sin validar con servicios reales**: series con TheTVDB, la detección de un duplicado
>   real (rama «reused») y el aviso de copia del XML ante un fallo de entrega.

> **«Subir» desde un enlace de AllDebrid o un NZB (2026-12-15)** — **Implementado y simulado;
> sin validar con servicios reales**: además de archivos del equipo, «Subir» acepta un enlace
> (hoster o magnet) si hay cuenta de AllDebrid, y archivos `.nzb` (botón o arrastrándolos) si
> hay una cuenta de Usenet de descarga. El contenido va en streaming a Usenet como en
> «Colaborar»: no se descarga nada a disco.
> - Listado (`crates/worker/src/local_remote.rs`, `list_remote_link`/`list_remote_nzb`):
>   vídeos y subtítulos con su tamaño. Del NZB se leen los nombres reales del primer artículo
>   (asuntos ofuscados), sin inspeccionar lo que el asunto ya dice que no es multimedia (PAR2,
>   NFO…). Las cabeceras MKV/MP4 se leen en streaming con `StreamProbe` (como mucho 16 MiB
>   del principio; en un MP4 con `moov` al final, también los últimos 8 MiB). Un nombre sin
>   extensión se acepta si sus primeros bytes son de un contenedor de vídeo.
> - Los comprimidos y partidos se abren desde 2026-12-15 (ver la entrada siguiente); solo se
>   cuentan y avisan los que no se pueden leer (comprimidos de verdad, incompletos, `.7z`/`.zip`).
> - Renombrador: `Session::add_remote` agrupa e identifica los archivos remotos con la misma
>   lógica que `scan` (dividido en recogida + `ingest`, sin cambiar su comportamiento), sobre
>   rutas ficticias que nunca se leen ni se escriben; `upload_plan` lleva el origen y qué
>   archivo es cada uno. Comandos `up_add_link` y `up_add_nzb`; la fila muestra «AllDebrid» o «NZB».
> - Subida: `LocalJob.remote` (`RemoteOrigin`: enlace, o ruta + SHA-256 del NZB) y
>   `LocalFile.remote` (índice, nombre, carpetas, tamaño e id del proveedor). Al subir se vuelve
>   a resolver el enlace y cada archivo se busca por id o por nombre + carpetas + tamaño (el
>   orden puede cambiar); un NZB modificado da `nzb_changed`. Un trabajo NZB reparte la cuenta
>   compartida entre descarga y subida como en «Colaborar». La comprobación de duplicados
>   calcula las huellas sobre las fuentes remotas. Los trabajos guardados antes siguen cargando
>   (campos opcionales); el protocolo con el coordinador no cambia.
> - Pruebas: `remote_link_files_are_streamed_with_normalized_names` (magnet en `alldebrid_mock`
>   con el orden cambiado entre el listado y la subida, `.rar` descartado, reanudación
>   idempotente, archivo desaparecido) y `nzb_contents_are_uploaded_again` (NZB de `MockNntp`
>   resubido con nombres nuevos y SHA-256 igual; NZB modificado). Unitarias de sondeo MKV y MP4
>   con `moov` al final, clasificación de nombres, `add_remote` y compatibilidad de trabajos
>   antiguos. UI revisada con `VITE_MOCK=1`.
> - **Sin validar con servicios reales**: enlace y magnet con AllDebrid real, NZB de un
>   indexador real (nombres ofuscados, artículos que faltan en una cuenta y están en otra).

> **«Subir» desde una URL directa (2026-12-15)** — **Implementado y simulado**. «Añadir enlace»
> admite archivos accesibles por HTTPS sin cuenta de AllDebrid. Se leen el nombre y tamaño
> anunciados por el servidor, y el motor de transferencia descarga y publica a la vez con
> memoria acotada. Admite volúmenes RAR sin compresión y archivos partidos si el servidor
> permite leer rangos. El cliente rechaza páginas HTML y aplica las comprobaciones de red
> existentes, también al seguir redirecciones. Las URLs firmadas se guardan en el almacén
> de secretos. Si no hay llavero, quedan disponibles durante la sesión.
> Las pruebas usan orígenes HTTP y NNTP simulados con y sin rangos y verifican el SHA-256
> del vídeo subido desde un enlace simple y desde un RAR por partes.
> Si un servidor no admite rangos, la app pide confirmación antes de guardar en disco
> los volúmenes del conjunto. Los archivos completos quedan en la carpeta que muestra
> la app y se pueden reutilizar si el enlace caduca. El usuario elige si los añade
> a «Subir» o si pone en cola los vídeos listos en cuanto acabe la descarga, con
> la cuenta de subida seleccionada. Los que necesitan revisión quedan en la lista.
> Durante la descarga completa se muestran los bytes guardados, el porcentaje y la
> velocidad. Cancelar detiene la descarga y elimina la copia parcial. **Simulado**.
> Los ZIP de un solo archivo, incluidos los ZIP64, se leen por rangos mediante su
> directorio central. Los vídeos y subtítulos guardados sin compresión ni cifrado
> se suben desde el ZIP. Si el servidor devuelve el archivo entero, se ofrecen las
> mismas opciones de descarga y subida que para RAR. **Simulado** con un ZIP64
> disperso de 66 GB y con ZIP servidos por HTTP de prueba con y sin rangos.

> **«Subir» desde RAR en volúmenes y archivos partidos (2026-12-15)** — **Implementado y
> simulado; sin validar con servicios reales**: los `.partNN.rar`, `.rar`+`.rNN` y `.001`…
> de un NZB, de un enlace de AllDebrid o del disco (al añadir archivos o carpetas) se abren
> sin extraer ni descomprimir nada: cada vídeo o subtítulo de dentro es un elemento más, con su
> nombre real, y se sube en streaming leyendo de los volúmenes.
> - Crate nuevo `crates/rar` (`reborn-rar`, código propio a partir de la nota técnica pública de
>   RARLAB; UnRAR no es compatible con GPL): cabeceras RAR 5 y RAR 4, miembros **guardados**
>   (método 0), AES-256 de RAR 5 con cabeceras cifradas (PBKDF2-HMAC-SHA256, comprobación de
>   contraseña), CBC continuo entre volúmenes y lectura desde cualquier posición
>   (`MemberSource: ByteSource`). Un `.001` es la concatenación de sus partes. Los comprimidos
>   de verdad se listan como no legibles (un descompresor posible: el RAR 5 de `compcol`, MIT).
> - Contraseña: la del `<meta type="password">` del NZB; para enlaces y archivos del disco la
>   UI la pide («Abrir») y se guarda en el almacén de secretos (`archive.<id>.password`).
> - «Añadir enlace» acepta todos los enlaces de un mismo conjunto, uno por línea. Si faltan
>   volúmenes, el aviso identifica el conjunto y conserva los enlaces pegados. **Simulado**
>   con varios enlaces de AllDebrid y una subida a NNTP de prueba. En 1fichier solo se
>   comprobó el nombre y tamaño anunciados en la página pública del primer volumen.
> - Trabajos: `RemoteFileRef.archive` (volúmenes + ruta dentro) y origen `RemoteOrigin::Disk`
>   para los del disco; trabajos antiguos siguen cargando. `NzbByteSource` guarda los primeros
>   64 KiB del primer artículo para no pedirlo dos veces; las cabeceras cuestan una lectura por
>   volumen (8 volúmenes a la vez).
> - Comprobado con las cabeceras reales de dos NZB (RAR 5, cabeceras cifradas, método 0): el
>   lector las descifra con la contraseña del NZB y rechaza una incorrecta; los datos
>   descifrados empiezan por la firma EBML de un MKV. Sin subida real todavía.
> - Listar un NZB con 99 volúmenes tarda 10–18 s (medido con dos NZB reales, solo lectura):
>   una lectura por volumen, tantos volúmenes a la vez como conexiones tenga la cuenta de
>   descarga (máx. 32), cabeceras de 4 vídeos a la vez y en rangos crecientes desde 1 MiB.
> - Solo se sube vídeo reproducible: lo demás que no es un extra habitual (una imagen de disco
>   `.iso` de un «COMPLETE BLURAY», un tipo desconocido) se nombra en un aviso al añadir.
> - Pruebas: unitarias del crate (RAR 5 con y sin AES, RAR 4, `.001`, volumen que falta,
>   contraseña incorrecta, rangos que cruzan volúmenes y bloques, una lectura por volumen) y
>   `encrypted_rar_volumes_in_an_nzb_are_uploaded_as_one_file`,
>   `archives_on_disk_are_uploaded_as_single_files` (worker, NNTP simulado). UI con `VITE_MOCK=1`.

> **Renombrador multimedia (pestaña de la app de escritorio, 2026-12-03)** — **Simulado**:
> renombrado local de películas y series que reproduce tinyMediaManager 3.1.18 con los
> ajustes de la versión «Palantir» (plantillas de `movies.json`/`tvShows.json`, prefijos de
> título, extensiones, `:` → `-` en películas, carpeta «Specials», idiomas ISO 639-2/T).
> Independiente de subidas, descargas, coordinador, Usenet, Telegram, AllDebrid, PAR2 y NZB.
> - Código en `apps/desktop/src-tauri/src/media_renamer/` (motor JMTE, parser de nombres y
>   episodios, puntuación de coincidencias y reglas de elección automática de tmm, TMDB v3,
>   TheTVDB v4 o TMDB TV si no hay clave de TheTVDB, MediaInfo) y `src/pages/MediaRenamer.tsx`.
> - MediaInfo: `<nombre>-mediainfo.xml`, `libmediainfo` cargada en tiempo de ejecución si está
>   instalada (`REBORN_MEDIAINFO_LIB`, junto al ejecutable o Homebrew) o, si no, lectura propia
>   de cabeceras MKV/MP4 marcada como aproximada. No se usa Java ni tmm.
> - Claves de TMDB/TheTVDB en el llavero (`media_renamer.*`), de sólo escritura desde la UI;
>   ninguna clave en el código. Peticiones con `net_guard` (STRICT).
> - Renombrado que nunca sobrescribe (`renamex_np(RENAME_EXCL)` / `renameat2(RENAME_NOREPLACE)` /
>   `MoveFileExW` sin reemplazo), detección de conflictos y duplicados antes de renombrar,
>   reversión por elemento si falla a mitad y «Deshacer último».
> - Pruebas: 48 (+1 manual con vídeo real) en `cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml`, incluidas
>   las de extremo a extremo contra `reborn_testkit::metadata_mock` (TMDB/TheTVDB simulados:
>   paginación, 429, token caducado, IMDb, episodios es→en, escaneo → identificación →
>   elección manual → renombrado). UI revisada en navegador con IPC simulado.
> - Binarios del RAR de Palantir comprobados sin ejecutarlos: los 90 archivos presentes coinciden
>   con los SHA-256 de `digest2.txt` de getdown; las 2287 entradas de `tmm.jar` llevan la fecha del
>   build oficial (2023-02-12) y los literales de las clases de renombrado y análisis coinciden con
>   la fuente de 3.1.18. `MediaInfo.dll` (sólo Windows) es la 22.12 oficial. La personalización de
>   Palantir está sólo en `data/` (`tmm.json`, `movies.json`, `tvShows.json`), que es lo portado.
> - Desviaciones documentadas en el código: no se apilan carpetas (`CD1/`, `CD2/`), los `.nfo`
>   no se tocan (Palantir los borraría) y el modo «una película por carpeta» exige año en la carpeta.
> - `libmediainfo` 22.12 oficial incluida en la app (`scripts/fetch-mediainfo.sh`, SHA-256 fijado):
>   la de Windows y la de macOS son idénticas byte a byte a las de Palantir; Linux usa la
>   compilación autocontenida de MediaArea (sólo depende de libc/libstdc++/zlib). Probada en local
>   cargándola desde Rust (versión 22.12) con un MKV real HEVC + E-AC-3/AC-3: mismos datos que el
>   lector propio.
> - **Sin validar con servicios reales** (sin claves de TMDB/TheTVDB).

> **Tubería de trabajos: prefetch y completado en segundo plano (2026-12-06)** — **Simulado**
> (tests con mocks; medición del hueco entre trabajos de producción: ~5–6 s p50 entre el
> último artículo del trabajo N y el primero del N+1, 14–15 % del tiempo):
> - Protocolo: `ClaimRequest.prefetch` (`#[serde(default)]`). Con `prefetch: true`, un worker
>   con exactamente una asignación activa puede recibir una segunda — nunca tres. Los
>   coordinadores antiguos ignoran el campo y responden Empty (busy): el worker simplemente
>   no hace prefetch.
> - Worker: cuando la fase de datos del trabajo actual termina (`on_finalize` en
>   `RunObserver`, disparado por `transfer_job_with_observer` antes de publicar los volúmenes
>   PAR2), una tarea en segundo plano reclama con `prefetch: true`, consulta los metadatos
>   en AllDebrid y arranca sus heartbeats. Al arrancar el siguiente trabajo se reutilizan
>   los metadatos. `link/unlock` se hace al abrir el archivo. Si la preparación detecta un
>   enlace caído, se informa con `fail()` y se intenta otro. Los metadatos caducan
>  (`MAX_PREFETCH_AGE`, 10 min): si esperó demasiado, se resuelve de nuevo.
> - Worker: `client.complete()` (con sus reintentos) se envía en segundo plano
>  (`Completions`, máximo 2 en vuelo) mientras se resuelve el prefetch. El worker conserva
>  los heartbeats de la asignación terminada durante el envío y sus reintentos. El apagado
>  limpio espera hasta 60 s por los envíos pendientes. El trabajo N+1 publica cuando acaba
>  el N y se registra su resultado para la deduplicación.
> - Pruebas (mocks) del límite de dos asignaciones, de la entrega del primer resultado
>  mientras AllDebrid retiene la respuesta de metadatos del segundo enlace, de la sustitución
>  de un enlace preparado que está caído y del apagado con envíos pendientes. Un prefetch en
>  curso se espera (nunca se aborta,
>  para no dejar asignaciones huérfanas); los enlaces NZB no se resuelven con AllDebrid; el
>  trabajo preparado se devuelve a la cola si el worker se para, se pausa o va a actualizarse.
>  **Pendiente** el efecto de este ajuste de entrega en NNTP real.

## Resumen por fase

| Fase | Estado |
|---|---|
| 1. Investigación técnica | Hecha → `docs/research.md` |
| 2. PoC del motor | **Simulado**: streaming → yEnc → NNTP → NZB → reconstrucción con SHA-256 idéntico; memoria acotada hasta 100 GB |
| 3. Proveedores | AllDebrid **Simulado**; NNTP+TLS **Simulado**; llavero del SO **Implementado** (no probado con el llavero real para no tocar el del usuario); checkpoints **Simulado** |
| 4. Motor completo | concurrencia, backpressure, pausa/reanudación, limitadores en caliente, nombres aleatorios, descansos/cuotas/horarios **Simulado** |
| 5. Coordinador | cola, leases, heartbeats, reaper, reanudación del trabajo en curso tras reinicio del worker (mismo assignment, token rotado, `resumed`), deduplicación, catálogo, NZB, auth **Simulado** (incluida concurrencia de 50 workers) |
| 6. Búsqueda | catálogo interno + Newznab **Simulado**; validación real **Bloqueado** (sin indexador, no bloquea el MVP) |
| 7. Escritorio (Tauri) | **Implementado**: asistente, inicio, transferencias, NZB, colaborar, ajustes, bandeja, es/en; UI verificada en navegador con IPC simulado; `.app` de macOS compilado y arrancado |
| 8. Panel admin | **Implementado** y verificado en navegador contra el coordinador real local (login, importación, tokens, móvil) |
| 9. Seguridad/distribución | gitleaks (hook + CI), cargo-deny OK, workflows de CI **Implementado**; imágenes Docker coordinador/worker **construidas** y coordinador **probado con compose** (healthy, no root, sólo lectura, panel embebido, ~4 MB RAM); imagen del worker **publicada** en Docker Hub como `reborndocker/reborn-worker` (amd64/arm64, workflow `docker.yml`; primera publicación `edge` el 2026-12-07: `--version` y `--help` en ambas arquitecturas, usuario `nonroot`, sin alta termina con «not joined to a coordinator»; sin probar con coordinador real); guía con Docker Compose (`docs/worker-docker.md`) y variante con interfaz web (`compose.worker-web.yaml`), probadas en local con cuentas falsas (login y asistente en el navegador); DMG local falló por permisos de automatización de Finder (CI lo genera) |
| Compatibilidad NZB | **Probado con clientes reales** (SABnzbd 5.1.3, NZBGet 26.3) contra NNTP simulado: SHA-256 idéntico en todos los casos; limitación documentada de NZBGet con varios archivos del mismo tipo y nombres aleatorios (docs/compatibility.md) |
| 10. Validación final | **Bloqueado**: requiere credenciales reales y autorización de publicación |

## Pruebas y resultados

- `cargo test --workspace`: **139 pruebas, 0 fallos** (+1 de memoria manual).
  E2E del motor repetidas 5 veces y del modo coordinado 4 veces sin fallos.
- `cargo clippy --workspace --all-targets -- -D warnings`: limpio.
- Remitente y Message-ID aleatorios por trabajo (D32): pruebas de formato y
  unicidad, persistencia en reanudación, actualización de bases de checkpoint
  anteriores y E2E que comprueba el `From:` de cada artículo publicado.
- `cargo deny check`: advisories, bans, licenses, sources OK (tras sustituir
  `chrono`/`chrono-tz`, marcados sin mantenimiento, por `jiff`).
- Memoria (release, macOS arm64): 1 / 10 / 100 GB, heap vivo pico 28 / 35 /
  84 MB (42 MB del índice del mock), ~570–608 MB/s, SHA-256 y CRC32 de cada
  segmento verificados.
- Frontends: `tsc --noEmit` y `vite build` OK (admin y escritorio).
- Cola de NZB externos en **Catálogo → Cola de NZB externos**. Acepta lotes
  generados por `scripts/external-nzb-batches.py`, recupera el XML de NZBIndex,
  lo guarda en el catálogo con las asociaciones TMDB y envía el adjunto al
  Telegram configurado. Registra el identificador de mensaje. La cola persiste
  en SQLite y deja para revisión los envíos sin confirmación. **Simulado**
  (reanudación, deduplicación, entrega del adjunto y registro del recibo).
  **Validado real** en `reborn-vps` el 2026-11-30 con *La Odisea*
  (TMDB 1368337). El SHA-256 del NZB del catálogo coincide con el de NZBIndex
  y Telegram confirmó el adjunto con el mensaje 18. El piloto procesó un
  único elemento y no transfirió vídeo.
  Nombre del adjunto y resumen de Telegram enriquecidos a partir del
  asunto de la publicación y los metadatos del NZB. Incluyen el nombre
  publicado, el tamaño anunciado, la fecha, los datos TMDB y el SHA-256
  del adjunto. **Simulado** (adjunto multipart y descarte de NZB que solo
  contienen archivos `.bin`).
  **Validado real** en el Mac el 2026-11-30. La cola contiene las 189.524
  referencias de los 948 lotes. Telegram confirmó el reenvío de *La Odisea*
  con el mensaje 19. El panel muestra los totales por estado y se comprobó
  el reenvío de dos NZB cuya codificación se reparó conservando los mismos
  identificadores y números de segmento.
  La descarga de dos NZB en paralelo funciona de forma independiente del
  envío secuencial a Telegram. El grupo utiliza un intervalo de 3,1 s y
  los reintentos por límite de envíos quedan persistidos en SQLite.
  El búfer admite hasta 120 NZB sin enviar y reserva 5 GiB libres en Unix
  antes de iniciar más descargas. **Validado real** en el Mac el 2026-11-30
  con el mismo catálogo, las mismas 189.524 referencias y los 148 recibos
  previos conservados tras actualizar el coordinador.
  Los enlaces de NZBIndex pueden importarse en la cola normal de workers
  con `reborn-coordinator import-nzb-worker-links`. Los workers compatibles
  reconstruyen los artículos por NNTP en streaming y generan un NZB nuevo
  con nombres aleatorios. **Simulado** con NNTP local, incluida la lectura
  desde un desplazamiento y la comprobación de SHA-256 tras republicar.
  **Validado real** en el Mac el 2026-11-30 para el alta de los 189.524
  enlaces. La cola de workers queda en pausa y la importación automática
  de NZB desactivada. **Pendiente** la publicación en Usenet real.
  Piloto real del worker actualizado el 2026-12-01 con *Amores circulares*
  (TMDB 954323). **Bloqueado** porque Usenet.Farm devolvió NNTP 430 para
  el primer segmento en dos intentos. NZBIndex y Binsearch apuntaron a
  la misma publicación. No se inició ningún envío NNTP y la cola sigue
  en pausa.
  Piloto alternativo el 2026-12-01 con *Bateadores 1x25*. **Validado real**
  en Usenet.Farm usando su servidor IPv4. Se reconstruyeron los 399
  segmentos del original, se publicaron 556 segmentos con identificadores
  nuevos y el nombre aleatorio `iqb6wp6ch7ioqqaddjayytrtve.avi`, y el
  segundo archivo reconstruido dio el mismo SHA-256. La publicación se
  reanudó desde el progreso persistido tras una parada, sin reinicios de
  archivo ni segmentos huérfanos. El NZB quedó verificado en el catálogo
  y los 189.523 trabajos restantes siguen en pausa.
- gitleaks: sin hallazgos en el historial.
- Tamaño anunciado por AllDebrid distinto del real (error visto en un worker
  real: `size is 5210277942, expected 42`): en la recuperación por
  `SourceChanged`, el worker usa el tamaño que da el servidor de descarga para
  los archivos no terminados. **Simulado** (mock que anuncia 42 bytes); sin
  validar contra el caso real ni conocer aún por qué AllDebrid anunció 42.
- Nombre de archivo de relleno de AllDebrid (visto en real: `link/infos`
  devolvió "alldebrid.com for a fast premium link generator" para un `.mkv`
  de 1fichier): el resolver busca el nombre real en `link/unlock`, luego en
  `Content-Disposition` y luego en la URL de descarga. **Simulado** (mock). En
  real (2026-11-30) el mismo enlace dio el nombre correcto por las tres vías
  (`reborn probe` muestra ahora las tres), así que el relleno es puntual y no
  se ha podido reproducir.
- Falso `LINK_DOWN` de AllDebrid (reportado por usuarios, 2026-12-04:
  `link/infos` dice `LINK_DOWN` pero `link/unlock` sí desbloquea el enlace):
  el resolver ya no da el enlace por muerto solo por `link/infos`; lo confirma
  con `link/unlock` y, si desbloquea, usa su nombre y tamaño. **Simulado**
  (mock); pendiente de validar con un enlace real afectado.
- API pública Newznab en el coordinador (`GET /api`, sin clave, 120
  peticiones por minuto e IP): búsqueda por TMDB, temporada y episodio,
  por título y descarga del NZB; ver `docs/protocol.md`. **Simulado**
  (prueba HTTP de extremo a extremo con catálogo de prueba); pendiente de
  validar con Prowlarr/Sonarr y addons reales.
- Listas públicas del catálogo para clientes de streaming (issue #17):
  `GET /api/v1/public/catalog/{recent,new,popular}?type=movie|series`, una
  entrada por título; "novedades" con la fecha completa de TMDB (y barrido en
  segundo plano de lo ya cacheado) y "populares" por descargas `t=get` de 7
  días (una por IP, NZB y día; recuentos anónimos). Ver `docs/protocol.md`.
  **Simulado** (pruebas de store y HTTP); pendiente de validar con el cliente
  real y con el barrido sobre la base de producción.
- Estado y versión de los workers en el panel: pedir trabajo marca al worker
  disponible y cada petición registra la versión de su `User-Agent`.
  **Validado real** (VPS, 2026-12-04): `slc13` pasó a 0.1.11 y salió de
  "pausado" al desplegar.
- Panel del worker (Inicio): velocidad total, conexiones NNTP abiertas,
  cola y colaboradores activos de la red, estado de la conexión con el
  coordinador, último error en lenguaje claro, cuota diaria, caducidad del
  premium de AllDebrid y aviso de versión nueva. Coordinador: endpoint
  `GET /api/v1/worker/overview` (solo cifras agregadas) y respaldo de cada NZB
  en un grupo de Telegram configurable desde el panel. **Simulado** (falso
  servidor de Telegram, coordinador y worker de prueba) y UI revisada en el
  navegador con IPC simulado; sin probar con Telegram real ni en la app
  compilada.
- Borrado de entradas del catálogo desde el panel del coordinador
  (`DELETE /api/v1/admin/catalog/{id}`): si era el último archivo de su NZB,
  borra también el NZB y deja el trabajo como fallido para reintentarlo. El
  mensaje de Telegram ya no repite nombre y tamaño cuando hay un solo archivo.
  Borrado de trabajos que no están en curso (`DELETE /api/v1/admin/jobs/{id}`):
  lo publicado sigue en el catálogo y el enlace se puede volver a importar.
- Cada enlace se importa como película (`tmdb,enlace,prioridad,calidad,audio`)
  o episodio (`tmdb,temporada,episodio,enlace,prioridad,calidad,audio`); todos
  los campos son obligatorios y las líneas incompletas se rechazan indicando
  línea y motivo. El catálogo hereda esos datos; se pueden editar (validados)
  en Trabajos y Catálogo, con pestañas Películas / Series. **Simulado**
  (pruebas de store/API y panel revisado en local).
- Trabajos: paginación con total y tamaño de página; acciones masivas
  (eliminar, cancelar, reintentar, prioridad) sobre los seleccionados o sobre
  todos los que coinciden con el filtro (los que no aplican se saltan).
- Prioridad por contenido (TMDB; en series + temporada y episodio): lo nuevo
  se reparte antes que lo repetido (ya en el catálogo o subiéndose/subido por
  otro trabajo); los repetidos se importan igual, se marcan «Repetido» y se
  suben al final. **Simulado** (pruebas y panel en local).
- Reparto alterno (coordinador 0.1.33–0.1.34, desplegado el 2026-12-09): 1 película
  y 5 episodios por turno (ajustable en Ajustes, «off» = orden de siempre);
  cada tipo del estreno más antiguo al más nuevo y, en series, de S01E01 en
  adelante. Si un tipo se acaba sigue el otro; la prioridad manual y «nuevo
  antes que repetido» siguen mandando. La fecha se copia a `jobs.dispatch_date`
  con triggers (desde `content_meta` o, si falta, TMDB) para seguir eligiendo
  con un índice. **Simulado** (pruebas; en una copia de la base con ~580 000
  trabajos, elegir < 1 ms). Desplegado; orden observado en producción.
- Metadatos de catálogo: `reborn-coordinator import-meta CATALOGO.db` lee
  `pelis`/`series` (fecha, categoría, géneros) en solo lectura y guarda los
  géneros como ids de TMDB (`genres`, `content_genres`). Con moria: 30 271
  películas y 9 125 series, todas las de la cola con fecha. Importado en
  producción.
- Enlaces marcados caídos por error: `reset-unavailable movie|series
  [--apply]` (o Ajustes → «Enlaces marcados caídos») devuelve a la cola como
  nuevos los trabajos fallidos o en espera por enlace caído; otros fallos no se
  tocan. Ejecutado en producción para películas (72 717); series no.
- Títulos que TMDB no conoce (ids propios del catálogo, p. ej. 333432 «Looney
  Tunes»): van al final de su tipo y el panel, el catálogo público, las listas
  y Newznab usan título, sinopsis y portada del catálogo, indicando el origen
  (`meta_source` = `tmdb` | `catalog`; atributo Newznab `metasource`). Todo
  queda en `content_meta`: el archivo de moria no hace falta tras importarlo.
  **Validado real** (producción: moria importada, reparto observado).
- Importación de archivos de cualquier tamaño: el panel los envía por partes
  de ~2 MB con progreso; se aceptan comillas tipográficas y se avisa si la
  línea es del otro tipo. Índices para paginar y reparto por estado: con
  ~600 000 trabajos en local, importar 36 MB ≈ 13 s, cada página 20–100 ms,
  elegir el siguiente trabajo < 1 ms y eliminar todos ≈ 4 s. **Simulado**
  (medido en local, compilación release); sin desplegar.
  **Simulado** (pruebas de API); sin probar en el despliegue real.
- Revisión de seguridad independiente: 0 críticos/altos; 6 defectos medios/bajos corregidos con pruebas (ver docs/security.md).

- **NZB comprimidos en el coordinador** (D33): `nzb/{id}.nzb.zst` con zstd -3,
  ~4,2× más pequeños (estudio en `docs/nzb-compression.md`). La descarga
  devuelve XML normal y los `{id}.nzb` antiguos siguen funcionando.

## Interfaz web del worker

- **Implementado**. `reborn web` sirve el frontend que comparte con Tauri y
  ejecuta el worker coordinado en el mismo proceso. Usa loopback por defecto,
  contraseña obligatoria fuera de loopback y sesiones con CSRF. En un
  sistema sin llavero, usa las credenciales configuradas con `REBORN_*_FILE`.
- **Simulado**. Pruebas de API con AllDebrid, NNTP y un coordinador local con
  datos sintéticos. En el navegador se comprobó el login, se completó el
  asistente y se transfirió un archivo sintético de 2,5 MB. Se comprobó el
  progreso, el total subido y el cierre de sesión.
- **Pendiente**. Validación con cuentas y coordinador reales, detrás de un
  proxy TLS y en la imagen Docker del worker.
- **Implementado / simulado**. Cambiar la dirección del coordinador sin perder
  el token (Ajustes → «Cambiar dirección», `coordinator_set_url`,
  `reborn coordinator url`). Se comprueba el token contra la dirección nueva
  antes de guardarla y el bucle en marcha cambia de dirección sin reiniciarse.
  Probado contra el coordinador simulado y en la UI con `VITE_MOCK=1`;
  pendiente de validar con el coordinador real.

## Bloqueos (requieren al usuario)

1. **Cuenta Usenet con permiso de publicación** + autorización expresa para una
   publicación real de prueba en un grupo autorizado.
2. **API key de AllDebrid** + enlace a contenido propio/autorizado.
3. Indexador Newznab (opcional; el usuario no tiene).
4. Certificados de firma (Apple Developer ID / Authenticode) para evitar
   avisos de Gatekeeper/SmartScreen.

## Despliegue

- Repositorio público en GitHub (2026-11-29).
- **Coordinador de producción en la VPS** (`reborn-vps`): binario
  `/usr/local/bin/reborn-coordinator` con el servicio systemd `reborn-coordinator`,
  datos en `/hdd/reborn` y Caddy delante (procedimiento en docs/deployment.md,
  «Sin Docker»). Ya no está en Dokploy; la primera prueba allí (2026-11-29, con
  `deploy/compose.dokploy.yaml`) dio `/healthz`, panel y login correctos.

- **Nombres siempre aleatorios** (D29): eliminada la opción de publicar con el
  nombre original en la app, la CLI y la configuración. Pruebas: el motor por
  defecto no deja el nombre en cabeceras ni NZB; una configuración antigua con
  `"naming": "original"` carga y se ignora.
- **Comunidad en el Inicio** (D31): apodo, colaboradores conectados, velocidad
  de toda la red, ranking y progreso del catálogo. Pruebas: unitarias del
  coordinador (agrupación por apodo, anónimos, velocidad entre heartbeats,
  títulos, ranking con el propio puesto, interruptor), HTTP (perfil, caché,
  interruptor) y extremo a extremo con un worker real contra NNTP simulado.
  Carga medida: 300 000 trabajos y 300 equipos → cálculo ~60 ms, 200
  peticiones simultáneas en 1 s, 13 MB de RAM.

- **Generación PAR 2.0 en streaming** (D37): implementada en `crates/par2`
  (0 dependencias externas, 0 disco, SIMD `AVX2`/`SSSE3`/`NEON` + pool por
  núcleo, activada por defecto al 5 % con techo de RAM auto-dimensionado a la
  máquina — `clamp(RAM total / 16, 128 MiB, 1 GiB)`, `/proc/meminfo` en Linux,
  128 MiB si no se detecta; un `--par2-max-ram` explícito siempre gana y el
  valor auto no se persiste —) e integrada
  en motor, checkpoint SQLite (`par2_sets`), worker, CLI (`--par2`,
  `--par2-max-ram`) y coordinador (`accepts_par2_companions`). Validado con
  `par2cmdline` 0.8.1 real (verificación y reparación de archivos MKV con
  *slices* destruidos), pruebas E2E/coordinadas contra NNTP simulado y
  compilación cruzada `x86_64-pc-windows-msvc`. Pendiente: validación con
  publicación real en Usenet y ejecución nativa en Windows/x86_64.

- **Verificación distribuida de réplicas en Omicron** (D40, 2026-12-04) —
  **Simulado**.
  - La migración 10 encola los NZB existentes para comprobarlos en Omicron.
    Mantiene las cuentas opcionales del coordinador para el respaldo. Los
    workers con acceso a Omicron reciben tareas con hasta 20 000 segmentos
    comprimidos con zstd. El planificador reduce el tamaño a 5 000 segmentos
    por conexión disponible, con un máximo de cuatro y un lease de 150 s.
  - `STAT` comprueba cada segmento. Una muestra de hasta 16 `BODY` comprueba
    CRC32, tamaño y parte yEnc. Si hay un segundo worker disponible, comprueba
    esa muestra y algunos segmentos al azar. Un tercero resuelve las
    discrepancias. Sin veredicto de desempate, los segmentos en disputa se
    consideran pendientes de confirmar. Se conserva el historial por worker,
    tarea e índices comprobados.
  - El primer pase se programa a +1 h. Se reintentan los segmentos que
    fallaron a +3 h, +6 h, +12 h y +24 h desde la publicación. Un fallo
    confirmado al final de la ventana marca el NZB `unavailable` y reencola
    su trabajo con un checkpoint nuevo. El mantenimiento toma 32 segmentos
    diarios por NZB verificado y admite hasta 600 muestras por hora en toda
    la red.
  - Newznab aplica el mismo filtro a búsquedas y descargas. Con un comprobador
    de Omicron visto en las últimas 24 h, sirve sólo NZB `verified`. Sin
    comprobadores recientes, también sirve NZB `complete`. El panel muestra
    el estado de cada NZB, segmentos presentes, workers, hora de comprobación,
    tareas en cola y spools detectados.
  - **Rendimiento simulado**, medido en el PC de pruebas en modo
    `release` (`cargo test --release -p reborn-coordinator benchmark_replica
    -- --ignored --nocapture`). Un worker con cuatro conexiones a
    `MockNntp` completó **118,06 tareas/min** de 20 000 segmentos
    (**39 353 STAT/s**), con muestras `BODY` incluidas. Una asignación
    con Message-ID aleatorios ocupó **887 936 bytes** en el JSON de
    transporte, de los que **665 822 bytes** corresponden al bloque zstd
    antes de codificarlo en base64url.
  - Con **10 000 NZB** en SQLite en memoria, seleccionar 16 planes
    vencidos costó **31,9 µs**. Seleccionar e instalar un plan de prueba
    costó **106 µs**. Asignar, codificar y liberar una tarea corta
    costó **91,7 µs**. Estas cifras excluyen la lectura de NZB y la red.
  - **Pendiente** la validación del flujo distribuido completo con
    proveedores reales.

## Pendiente (sin bloqueo)

- Imagen Docker multiarch del **coordinador** en Docker Hub: workflow en
  Reborn288/reborn-coordinator#3 (borrador). Aparcada: por ahora sólo se publica
  la del worker.
- Verificación completa de coincidencias descargando en streaming desde la UI
  del coordinador (hoy: la confirmación exige un SHA-256 verificado manualmente).
- Actualizaciones automáticas firmadas (estructura de Tauri preparada,
  `createUpdaterArtifacts: false` hasta tener claves de firma).
- Modo coordinado con más de una transferencia simultánea (el modo
  independiente ya respeta `max_concurrent_jobs`, 1 por defecto; el bucle
  coordinado procesa un trabajo cada vez).
- Pestaña «Subir»: entrega real validada con una película (TMDB); falta validar
  series con TheTVDB y la detección de un duplicado real con el coordinador.
- «Subir» desde enlace de AllDebrid o NZB y desde RAR en volúmenes: validar con
  servicios reales (un NZB con RAR 5 cifrado de verdad). Pendientes: RAR comprimido
  (descompresor RAR 5 secuencial), RAR 4 cifrado, magnets que AllDebrid aún prepara y
  el origen Telegram.
- Renombrador multimedia: validar con claves reales de TMDB/TheTVDB y con las
  instalaciones de la release (macOS, Windows y Linux) que la `libmediainfo` incluida carga.
