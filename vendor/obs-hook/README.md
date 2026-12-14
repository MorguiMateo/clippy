# Hook de captura de OBS Studio

Archivos de [OBS Studio](https://obsproject.com) 32.1.2, sin modificar y con su firma digital ("OBS Project, LLC").
Van adentro del exe de Clippy (`src/record/hook.rs`) para tomar la imagen del juego cuando Desktop Duplication no la
ve, sin necesitar OBS instalado.

| Archivo | Qué hace |
|---|---|
| `graphics-hook64.dll` | El hook (1.8.7): copia cada imagen que presenta el juego a una textura compartida en la placa. |
| `inject-helper64.exe` | Lo carga en el juego en modo compatible con anticheats (`SetWindowsHookEx`). |

No se modifican: la firma es lo que hace que los anticheats (Vanguard, Easy Anti-Cheat, BattlEye…) los acepten. Para
actualizarlos, copiar los de una instalación nueva de OBS (`data\obs-plugins\win-capture\`) y revisar que el protocolo de
`shared/obs-hook-config/graphics-hook-info.h` siga siendo el de `hook.rs`.

## Licencia

OBS Studio es software libre bajo la GNU General Public License, versión 2 o posterior (compatible con la GPL 3 de
Clippy). El código fuente exacto de estos archivos está en
<https://github.com/obsproject/obs-studio/tree/32.1.2/plugins/win-capture>
(`graphics-hook/` e `inject-helper/`). Copyright (C) OBS Project y sus colaboradores.
