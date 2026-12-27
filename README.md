# Clippy

Grabador de repeticiones instantáneas para Windows, ultraliviano: graba siempre en segundo plano
(en RAM) y con una tecla (F9) guarda los últimos segundos como MP4. Todo el video pasa por la GPU
(DXGI Desktop Duplication → D3D11 NV12 → encoder H.264 o H.265 por hardware de Media Foundation). Si la placa no
tiene encoder de video, usa el H.264 de Windows por procesador, hasta 1080p a 30 fps.

Con otra tecla (F11) graba de largo, de un toque al siguiente, en un solo MP4. Es el mismo video que ya se comprime para
los clips, con la misma calidad: solo se suma escribirlo en el disco. El archivo se escribe de a partes: si se corta la luz
o se cierra Clippy de golpe, lo grabado se recupera al volver a abrirlo.

Se le puede sumar la cámara, siempre o solo mientras se graba, en el lugar y del tamaño que se elija. La achica y la pone
sobre la pantalla la placa, en la misma pasada que convierte el video.

El juego, Discord, la música, el micrófono y el resto se guardan además en pistas aparte, y en el editor se puede sacar la
que uno quiera. La primera pista es la mezcla de todo, así el video se escucha entero en cualquier lado. "Música" es un programa
aparte, como Spotify: lo que suena en el navegador va con el resto.

Descarga y novedades en [clpy.vercel.app](https://clpy.vercel.app). Las versiones se publican en
los [Releases](https://github.com/MorguiMateo/clippy/releases) de este repo, que es donde las busca
el actualizador automático.

## Compilar

```bash
cargo build --release
```

El exe queda en `target/release/clippy.exe`. Para publicar se renombra a `Clippy.exe`
(el actualizador busca ese nombre exacto en el último release de `MorguiMateo/clippy`).

Para probar mientras desarrollás, con los modos de prueba sin ventana (no van en el exe publicado).
Compila en segundos porque no usa LTO; queda en `target/fast/clippy.exe`:

```bash
cargo build --profile fast --features devtools
```

## Modos del mismo .exe

| Argumentos | Qué hace |
| --- | --- |
| (ninguno) / `--background` | Grabadora con ícono en la bandeja (`--background`: sin abrir la ventana, para el inicio con Windows). Si ya hay una abierta de una versión anterior desde otro .exe, la cierra, se copia encima de ese .exe y lo vuelve a abrir. |
| `--settings` | Ventana principal / ajustes. |
| `--editor [archivo]` | Editor de clips. |
| `--apply-update <ruta>` | Lo usa el actualizador: reemplaza el exe instalado y lo vuelve a abrir. |

Solo con `--features devtools`:

| Argumentos | Qué hace |
| --- | --- |
| `--test <seg> <carpeta> [game\|desktop\|mic\|juegos\|cursor\|hevc\|grabar\|camara\|grabar-camara\|720\|1080\|1440]` | Graba, guarda un clip y sale (imprime el encoder y el juego detectado; `cursor` dibuja el cursor del mouse; `hevc` graba en H.265; un número elige la resolución del clip). `grabar` hace además una grabación larga; si se la mata en el medio, la corrida siguiente en esa carpeta recupera el archivo. `camara` muestra una cámara todo el tiempo y `grabar-camara` solo durante la grabación larga: piden `CLIPPY_TEST_CAMERA=<video>`, un archivo que hace de cámara (cuando termina, es como si se desenchufara), así ninguna prueba prende la de verdad. Con la variable `CLIPPY_CPU_ENCODER=1`, codifica con el procesador como en una placa sin encoder; con `CLIPPY_TEST_LOST=<seg>`, a esos segundos se pierde la placa una vez, como en un reinicio del driver; con `CLIPPY_TEST_STALL=<seg>`, la captura se traba pasado ese tiempo; con `CLIPPY_TEST_FREEZE=<seg>`, el hilo de grabación queda colgado para siempre. |
| `--test-fullscreen <ancho>x<alto> <seg> [alttab]` | Un juego de mentira en pantalla completa exclusiva (cambia el modo de video, como una resolución estirada); con `alttab`, sale y vuelve cada 6 s. Corré una copia del exe con otro nombre para que cuente como juego. |
| `--test-soak <minutos> <carpeta> [escenario\|-] [segundos entre clips]` | Graba un rato largo midiéndose a sí misma y deja un informe de rendimiento y fugas (ver [Medir el rendimiento](#medir-el-rendimiento)). |
| `--test-bench <carpeta> [segundos] [escenarios]` | Corre la grabadora en varias situaciones, una por una (un video, la placa al 100 %, el procesador al 100 %, fallas de la placa), y las compara en una tabla (ver [Benchmarks](#benchmarks)). |
| `--test-scene <seg> [ms=<n>] [fps=<n>] [pasadas=<n>] [vram] [cpu] [oculto] [chica]` | La imagen que graban los benchmarks: cambia entera en cada cuadro y ocupa la placa lo que se le pida (`ms` por cuadro; sin `fps`, al 100 %). Corré una copia del exe con otro nombre para que cuente como juego. |
| `--test-gpu-hang` | Cuelga la placa hasta que Windows corta a este proceso (unos 5 s): congela la pantalla y puede cerrar otros programas. |
| `--test-mic` | Cuánto audio entrega cada micrófono en 3 s. |
| `--test-tone <hz> <seg> [volumen] [salida]` | Un programa que hace sonar un tono (0: ruido). Una copia del exe llamada `Discord.exe` o `Spotify.exe` hace de ese programa. Con `CLIPPY_TEST_SOUNDS=<pid>`, la grabadora oye solo lo que abrió ese proceso; `CLIPPY_TEST_GAME=<pid>` y `CLIPPY_TEST_MIC=<pid>` hacen de juego y de micrófono: así se prueban las pistas sin grabar lo que suena en la PC. |
| `--test-sounds <archivo> <hz>...` | En qué pista del archivo está cada tono, qué tan fuerte y desde cuándo hasta cuándo. |
| `--test-download` | Descarga la versión publicada como el botón "Actualizar". |
| `--test-export`, `--test-frame`, `--test-strip` | Pruebas del editor (ver `src/editor/devtools.rs`). |
| `--settings` o `--editor` con `CLIPPY_TEST_WINDOW=<ancho>x<alto>` | La ventana se abre de ese tamaño y sin maximizar, para ver cómo queda angosta (`760x560` es la de ajustes más chica). |

## Medir el rendimiento

Hay tres formas de medir. Las tres son solo para Windows.

- **`--test-bench`**: corre la grabadora en varias situaciones, incluida la placa al 100 %, y las compara. Es lo primero
  para saber si algo la frena.
- **`--test-soak`**: la grabadora se mide a sí misma mientras graba y busca fugas. Es la completa, pero solo existe en el
  exe con `devtools`.
- **`tools\medir.ps1`**: mide desde afuera al Clippy que ya tenés abierto. Sirve con cualquier versión, también con las
  anteriores a `--test-soak`, para comparar.

### Benchmarks

Con un exe con `devtools` (ver más abajo cómo conseguirlo), en Git Bash y en una carpeta nueva:

```bash
target/fast/clippy.exe --test-bench "$TEMP/clippy-bench/prueba1" > bench.txt 2>&1
```

Tarda unos 50 segundos por escenario (12 minutos la suite entera) y **tapa la pantalla**: no uses la PC mientras corre. Esc en la escena la corta y queda lo
que ya se midió. Conviene cerrar tu Clippy antes.

| Escenario | Qué prueba |
| --- | --- |
| `escritorio` | El escritorio, sin nada en movimiento. |
| `video`, `video-hevc`, `video-sin-encoder` | Un video a pantalla completa que cambia entero en cada cuadro: en H.264, en H.265 y con el encoder por procesador. |
| `juego` | Un juego a 60 fps que usa cerca del 60 % de la placa. |
| `gpu-100`, `gpu-100-pesado`, `gpu-100-vram`, `gpu-100-hook` | La placa al 100 %: cuadros cortos, cuadros largos (30 fps), además con la memoria de video llena, y grabando con el hook de OBS. |
| `cpu-100`, `todo-100` | El procesador al 100 %, y las dos cosas. |
| `placa-perdida`, `hilo-colgado` | Fallas simuladas adentro de la grabadora: se pierde la placa, o el hilo de grabación queda colgado. |
| `cuelgue-placa`, `cuelgue-placa-hook` | Otro programa cuelga la placa de verdad, grabando el monitor o con el hook de OBS. Solo corren si se piden: congelan la pantalla unos segundos y pueden cerrar otros programas. Guardá lo que tengas abierto. No es un reinicio completo del driver: Clippy no pierde la placa (eso lo simula `placa-perdida`). |

Opciones, en este orden: cuántos segundos graba cada uno (40; con menos no se llega a llenar el buffer de 30 s) y cuáles
correr, separados por comas: `--test-bench <carpeta> 40 video,gpu-100`.

Un escenario que no llegó a probar lo que dice (la placa no llegó al 100 %, la grabadora no vio la escena) sale como
`NO VALE`, con el motivo. Las fugas no se buscan acá: para eso está `--test-soak`.

Deja `bench.md` (la tabla), `bench.json` y una carpeta por escenario con su informe, su `clippy.log` y su último clip. Qué mirar:
- **Freno más largo**: el rato más largo sin cuadros nuevos en el video, y si la grabación volvió sola.
- **Cuadros sin grabar** e **imágenes nuevas/s**: con menos imágenes nuevas que fps grabados, el video repite cuadros. En
  `escritorio` es normal.
- **Placa total**: con una NVIDIA la da su driver. En otras placas sale de los contadores de Windows, que con la programación
  de GPU acelerada por hardware pueden contar de menos.
- **fps de la escena sin → con Clippy**: cuánto le saca Clippy a un juego.

### Con Claude Code (lo más simple)

Abrí Claude Code en la PC con Windows, en este repo, y pedile algo como:

> medí el rendimiento 15 minutos con un juego y buscá fugas

> compará el rendimiento contra la 0.4.5

Claude usa la skill `rendimiento` (`.claude/skills/rendimiento/SKILL.md`): compila, corre la prueba aislada y la vigila en
vivo. Cada minuto ve una línea `ESTADO` y, en cuanto algo se sale de lo normal, una línea `AVISO`. Al final lee el informe
y te dice qué anda mal y en qué archivo mejorarlo.

Otros pedidos que entiende:

> medí 10 minutos el escritorio con el encoder por procesador

> grabá 30 minutos en "Solo juegos" y fijate si pierde memoria

> medí si este cambio mejoró el procesador comparado con main

Lo que necesita la PC:
- [Rust](https://rustup.rs) con las herramientas de compilación de Visual Studio (el instalador de rustup las ofrece).
- [Git para Windows](https://git-scm.com/download/win), que trae Git Bash.
- Claude Code.

La primera compilación tarda un par de minutos.

### A mano, con `--test-soak`

1. **Conseguí el exe con `devtools`**. Hay dos formas:
   - Compilarlo en este repo: `cargo build --profile fast --features devtools`. Queda en `target/fast/clippy.exe`.
   - Bajarlo sin compilar: en GitHub → Actions → **Build** → la última corrida de *Run workflow* → artefacto
     `Clippy-devtools.exe`. No es el exe publicado: no lo uses para jugar.
2. **Cerrá tu Clippy** (clic derecho en la bandeja → Salir) y lo que use mucho procesador o placa: si no, los números se
   mezclan.
3. **Corré la prueba en Git Bash**, cada una en una carpeta nueva y con su propio `APPDATA` (así usa los ajustes de
   fábrica y no toca los tuyos):

   ```bash
   D="$TEMP/clippy-perf/prueba1"; mkdir -p "$D/datos"
   APPDATA="$D/datos" target/fast/clippy.exe --test-soak 10 "$D" desktop 60 > "$D/consola.txt" 2>&1
   ```

   Los argumentos son `<minutos> <carpeta> [escenario|-] [segundos entre clips]`:
   - **Minutos**: para buscar fugas, 10 o más. Para comparar consumo alcanza con 3.
   - **Escenario**:
     - `desktop`: el escritorio y el audio del sistema.
     - `game`: el canal del juego.
     - `mic`: el micrófono.
     - `juegos`: el modo "Solo juegos".
     - `cursor`: el cursor dibujado.
     - `hevc`: H.265.
     - `grabar`: además, una grabación larga.
     - `camara` y `grabar-camara`: con una cámara simulada (`CLIPPY_TEST_CAMERA=<video>`) todo el tiempo, o solo durante la
       grabación larga.
     - `720`, `1080` o `1440`: la resolución del clip.
     - `-`: el de fábrica.
   - **Segundos entre clips**: cada cuánto guarda uno (60 si no se dice).
   - **Encoder por procesador**: poné `CLIPPY_CPU_ENCODER=1` antes del comando, como el `APPDATA`.
   - **Con un juego**: corré a la par el juego de mentira desde una copia del exe con otro nombre. Cambia la resolución
     del monitor mientras dura.

     ```bash
     cp target/fast/clippy.exe "$D/juego.exe"
     "$D/juego.exe" --test-fullscreen 1920x1080 660 &
     ```

4. **Seguila mientras graba**: en otra ventana de Git Bash, `tail -f "$D/consola.txt"`. Cada minuto sale una línea
   `ESTADO` y, si algo se sale de lo normal, una línea `AVISO`:
   - el encoder recibe menos cuadros de los pedidos;
   - se saltean cuadros;
   - una vuelta del hilo de grabación tarda más que un cuadro;
   - la RAM salta sin guardar un clip.
5. **Leé el resultado** en la carpeta:
   - `informe.md`: el veredicto (`OK` o `REVISAR`) y los avisos, más el consumo grabando y al guardar (procesador, placa
     por motor, RAM, memoria de video), los cuadros por segundo reales, cuánto se frena la grabación al guardar y la
     tabla de fugas.
   - `informe.json`: lo mismo, para comparar corridas.
   - `perf.jsonl`: una muestra por segundo.

   El exe sale con 0 si está todo bien, con 3 si hay algo para revisar y con 1 si no pudo medir.

**Cómo se buscan las fugas**:
- Desde que se llena el buffer, se toma el valor más bajo de cada tramo de 30 s (así no cuentan los picos de guardar un
  clip). Si eso sigue subiendo, el informe lo marca como "posible fuga".
- Se revisan la RAM privada, la RAM fuera de los buffers de video y audio, la memoria de video, los handles, los hilos y
  los objetos de Windows.
- Si sube la RAM privada pero no la de fuera de los buffers, no es una fuga: es el buffer, que pesa más cuando el video se
  mueve más.
- Al final se ve si quedaron hilos o handles sin soltar al cerrar la grabadora.

Medir cuesta alrededor de 1 % de un núcleo, sobre todo por los contadores de la placa. El informe dice cuánto fue y ya lo
descuenta.

### Desde afuera, con `tools\medir.ps1`

Con Clippy abierto y grabando, en la situación que quieras medir:

```powershell
powershell -ExecutionPolicy Bypass -File tools\medir.ps1 -Nombre 0.4.6
```

Aprieta sola tu tecla de guardar clip (guarda clips de verdad) y mide procesador, RAM, memoria de video y uso de la placa
antes, durante y después de cada uno. Deja en el Escritorio, en `clippy-medicion\`, un CSV por corrida (una fila por
segundo) y `resumen.csv` (una fila por corrida). Para comparar versiones, corré lo mismo con cada exe y mirá
`resumen.csv`. Opciones:
- `-Clips 5`: cuántos clips guarda.
- `-Antes 30`: segundos de grabación normal antes de cada uno.
- `-Despues 5`: segundos que sigue midiendo después de cada uno.

## Clippy contra Bals

`tools\versus.ps1` compara Clippy con [Bals](https://github.com/sconelli24/bals), otra grabadora de repeticiones, en tu
PC y en las mismas condiciones. Graba con cada uno por turnos, guarda un clip cada 30 s con su propia tecla y mide desde
afuera:
- procesador, RAM y memoria de video;
- cada motor de la placa;
- handles e hilos;
- cuánto tarda en salir el clip y cómo sale (bitrate, cuadros por segundo, duración).

Bals no está en este repo, porque no tiene licencia. El script baja el `bals.exe` de su última versión la primera vez.

### Con Claude Code

Abrí Claude Code en esta carpeta y pedile:

> Hacé un versus de Clippy contra Bals con 2 vueltas y decime dónde pierde Clippy y qué cambiarías para mejorarlo.

Usa la skill `versus` (`.claude/skills/versus/`), que es el ciclo completo:
1. Compila y corre el versus.
2. Lee el resultado.
3. Para cada cosa en la que Clippy pierde, busca la parte del código que la hace y mira cómo la resuelve Bals.
4. Propone el cambio. Si le decís que lo haga, lo hace en una rama y vuelve a medir para confirmar que mejoró.

### A mano

Con Clippy y Bals cerrados (el script abre los suyos, con carpetas de datos propias: no toca tus ajustes ni tus clips):

```powershell
cargo build --release
powershell -ExecutionPolicy Bypass -File tools\versus.ps1 -Vueltas 2
```

Mientras mide, una ventana a pantalla completa cambia en cada cuadro, como un juego. No la cierres ni uses la PC.
Tarda unos 15 minutos con 2 vueltas de 3 minutos. Deja en el Escritorio, en `clippy-versus\<fecha>\`:
- `versus.md`: la tabla, con la diferencia en % y quién gana cada fila.
- `versus.json`: los mismos datos.
- Una carpeta por corrida, con una muestra por segundo (`muestras.csv`) y el registro de cada programa.

Opciones:
- `-Ajustes fabrica`: cada uno como viene. A Bals se le pone grabar el monitor, porque de fábrica solo graba juegos.
  Sin la opción (`igualados`), los dos graban a 1080p, 60 fps, ~10 Mbps, sin micrófono ni cursor.
- `-Escena quieto`: el escritorio sin movimiento, en vez de la ventana que cambia.
- `-Minutos 5`: minutos que graba cada uno por vuelta.
- `-Vueltas 3`: cuántas vueltas. Alterna quién va primero y promedia.
- `-Clippy <exe>` / `-Bals <exe>`: otra versión de cada uno, por ejemplo tu rama contra `main`.

Para los cuadros por segundo del clip hace falta `ffprobe` (`winget install ffmpeg`). Sin él, el resto se mide igual.

## Mapa del código

```
src/
  main.rs          elige el modo
  config.rs        config.json (grabación, monitor, audio, atajos globales)
  log.rs           %APPDATA%\Clippy, clippy.log y marcas de tiempo
  mf.rs            Media Foundation y el formato de audio de toda la app (PCM 48 kHz estéreo, AAC)
  mp4.rs           el formato MP4: leer sus cajas, escribir una grabación de a partes y recuperar una cortada
  clipcache.rs     caché de forma de onda y fotogramas clave por clip (la escribe la grabadora, la lee el editor)
  app/             el proceso como app de Windows
    mode.rs        modos, argumentos, candados, títulos de ventana, mensajes a la bandeja
    tray.rs        bandeja, atajos globales, controla la grabadora
    update.rs      actualizaciones (una consulta por día a Releases, como mucho)
    status.rs      recorder.json: con qué graba y por qué no puede (lo lee la ventana principal)
    autostart.rs   inicio con Windows (HKCU\...\Run)
    keys.rs        nombres de teclas Win32
  bench/           benchmarks: los escenarios y la escena que se graba (solo con devtools)
  record/          grabación
    recorder.rs    hilo de grabación: captura -> encoder -> buffer -> guardar
    game.rs        qué es "el juego" (ventana en pantalla completa), para video y audio
    apps.rs        qué programas abiertos son Discord o de música, para sus pistas de audio
    cursor.rs      el cursor del mouse sobre la imagen del escritorio (en la GPU, antes de pasarla a NV12)
    camera.rs      la cámara: se lee en su hilo y se sube a la placa, que la pone en el video (convert.rs)
    recording.rs   la grabación larga: el hilo que escribe el archivo y recuperar las cortadas
    track.rs       las pistas de audio: la mezcla y las separadas, comprimidas a AAC (aac.rs) mientras se graba
    sounds.rs      sonidos simulados para probar las pistas (solo con devtools)
    dma.rs         copia de la imagen por el motor de copia de la placa, para cuando el juego la tiene al 100 %
    watch.rs       vigila al hilo de grabación: si se cuelga, sigue con otro
    capture.rs, convert.rs, encoder.rs, audio.rs, mux.rs, clock.rs
  settings/        ventana principal (mod.rs: estado; pages.rs: páginas)
  editor/          editor de clips (proceso aparte)
    mod.rs         ventana y bucle principal
    timeline.rs    pistas y piezas (video y audio unidos), imán, fundidos, deshacer
    playback.rs    reproducción: un reproductor por pieza que se ve o se oye, capas y fundidos
    export.rs      diálogo y trabajo de exportación
    panels.rs      barra de arriba y línea de tiempo (pistas, marcadores, clic derecho en un clip)
    browser.rs     panel de la biblioteca: elegir, carpetas, mover y mandar a la Papelera
    inspector.rs   panel del clip: imagen, velocidad y sonido
    preview.rs     vista previa: lienzo con su proporción y recorte de la imagen
    prefs.rs       editor.json (atajos, últimas opciones de exportación, paneles, imán)
    media.rs       exportar: copia sin recodificar o capas ubicadas y fundidas por GPU, velocidad, mezcla de audio
    shortcuts.rs, library.rs, player.rs, devtools.rs
  ui_kit/          estilo y widgets, ventanas nativas, íconos, sonidos
    watch.rs       despierta una ventana cuando algo cambia afuera (sin repintar en reposo)
```

## Archivos del usuario

Todo en `%APPDATA%\Clippy`: `config.json`, `editor.json`, `library.json`, `update.json`,
`clippy.log` y `cache\`.

## Publicar una versión

1. Subir la versión en `Cargo.toml`.
2. En GitHub → Actions → **Build** → *Run workflow*, con el tag (por ejemplo `v0.3.0`) y
   "Publicar el release" tildado. El workflow compila y sube `Clippy.exe` al release de este repo
   (si no existe, lo crea como borrador). Sin tildarlo, igual compila y deja el exe como artefacto descargable.
3. Escribir el texto del release para quien usa la app (Clippy lo muestra como novedades: títulos `#`,
   viñetas `-` y párrafos, sin `**` ni comillas invertidas) y recién ahí publicarlo. Un release publicado
   sin texto no muestra novedades.

## Licencia

[GPL-3.0-or-later](LICENSE). Podés usar, estudiar, cambiar y redistribuir Clippy; si distribuís una
versión modificada, tiene que ser con su código y bajo la misma licencia. El nombre "Clippy" y su
ícono no se pueden usar para identificar versiones modificadas.
