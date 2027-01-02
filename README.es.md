<div align="center">

<img src="assets/clipzy-icon.png" width="96" alt="">

# clipzy.

Una app de clips liviana y simple para Windows. Un solo archivo chico, sin
cuenta. Gratis y de código abierto.

[![Release](https://img.shields.io/github/v/release/f1oRi14/clipzy?color=5fbf7f)](https://github.com/f1oRi14/clipzy/releases/latest)
[![Build](https://github.com/f1oRi14/clipzy/actions/workflows/windows.yml/badge.svg?branch=main)](https://github.com/f1oRi14/clipzy/actions/workflows/windows.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

**[Descargar para Windows](https://github.com/f1oRi14/clipzy/releases/latest)** · [Página web](https://f1ori14.github.io/clipzy/es/) · [Ver el video](https://youtu.be/UwyT0J2UaYw) · [Read in English](README.md)

![La ventana de clipzy](docs/screenshot.png)

</div>

- Gratis y de código abierto. Sin cuentas, publicidad ni telemetría.
- Un solo `.exe` portable, que se actualiza cuando vos querés.
- Gráficos NVIDIA, AMD e Intel, integrados o dedicados, y un codificador por
  software si no hay ninguno.
- Guarda los últimos 30 segundos a 2 minutos, hasta 1080p a 60 FPS.
- Audio de la PC y micrófono, cada uno con su dispositivo y su volumen.
- Si la carpeta de clips está llena o desconectada, el clip va al escritorio.

Necesita Windows 10 u 11 de 64 bits. Windows N necesita además el Media Feature
Pack. Hasta ahora se probó en unas pocas PC, casi todas con gráficos NVIDIA y AMD.
Con Intel todavía no se probó.

## Uso

1. Bajá `clipzy.exe` desde [Releases](https://github.com/f1oRi14/clipzy/releases/latest),
   guardalo en una carpeta donde vaya a quedar y abrilo. Windows puede avisar que no
   conoce el programa, porque no está firmado.
2. Esperá a ver `RECORDING`.
3. Apretá `F8` para guardar un clip. La tecla, la carpeta y lo demás se cambian
   en la ventana.

Si un clip sale sin sonido, mirá los nombres al lado de `AUDIO` y `MICROPHONE`:
son los dispositivos que graba clipzy. Hacé clic ahí para elegir otros. Pasa cuando
Windows usa un dispositivo predeterminado y el juego usa otro.

La primera vez, clipzy toma los dispositivos predeterminados de Windows. Después solo
los cambiás vos: conectar un joystick no los cambia. Si se desconecta uno de los
elegidos, clipzy graba el predeterminado hasta que vuelva.

Cuando se guarda un clip aparece un aviso chico sobre el juego, o en otro monitor si el
juego está en pantalla completa exclusiva, donde Windows no muestra nada más. No sale en
los clips. En el menú, `CLIP ALERT` permite apagarlo, elegir dónde sale o
sumarle un sonido, con su propio volumen. El sonido puede quedar grabado en el clip siguiente.

clipzy graba el monitor principal. Si tenés más de uno, `MONITOR` en el menú los muestra
como están en tu escritorio: tocá el que querés grabar. Mientras no esté conectado,
clipzy graba el principal.

Al cerrar la ventana queda en la bandeja, junto
al reloj.

Cuando hay una versión nueva, clipzy abre su ventana una vez para avisarte, nunca encima
de un juego. Después queda una flecha verde arriba a la izquierda. Con un clic
se instala: clipzy la baja, se cierra y se vuelve a abrir. Para saberlo, le pregunta a
GitHub cuál es la última versión al abrirse y cada seis horas. No envía nada sobre vos
ni tus clips, y no instala nada hasta que hagas clic. Con `CHECK FOR UPDATES`, en el menú,
se apaga.

Si Windows 11 dibuja un borde amarillo en la pantalla, abrí el menú de arriba a la
derecha y elegí `REMOVE CAPTURE BORDER` o activá `FIX YELLOW BORDER`, la que aparezca. El borde nunca
sale en los clips.

## Problemas

Abrí el menú de arriba a la derecha y elegí `REPORT A PROBLEM`. Se abre GitHub con tu versión de clipzy y
de Windows, tu placa de video y los últimos avisos ya escritos; vos contás qué pasó.
Sin cuenta de GitHub, con `COPY` lo podés mandar de otra forma. clipzy nunca envía un
reporte por su cuenta.

Si clipzy no abre, [abrí un issue](https://github.com/f1oRi14/clipzy/issues/new/choose). El log
completo está en `%LOCALAPPDATA%\clipzy\logs`. Puede tener tu nombre de usuario de
Windows y los nombres de tus dispositivos de audio.
`clipzy.exe --compatibility-report` deja un reporte del hardware en la misma carpeta.

## Compilar

Está en el [README en inglés](README.md#build). Para colaborar, mirá
[CONTRIBUTING.md](CONTRIBUTING.md); podés escribir en español.

## Apoyar

clipzy es gratis y va a seguir siéndolo. Si te sirve, me podés invitar un cafecito.

[![Invitame un café en cafecito.app](https://cdn.cafecito.app/imgs/buttons/button_5.svg)](https://cafecito.app/f1ori14)

## Privacidad

Sin cuentas, publicidad ni telemetría, y tus clips nunca salen de tu PC. clipzy solo se
conecta a GitHub, para buscar versiones nuevas. Los detalles están en
[PRIVACY.md](PRIVACY.md#privacidad).

## Firma del programa

clipzy todavía no está firmado. Está previsto que use la firma gratuita para proyectos de
código abierto de [SignPath.io](https://about.signpath.io), con un certificado de
[SignPath Foundation](https://signpath.org). Las condiciones están en el
[README en inglés](README.md#code-signing-policy).

## Licencia

El código de clipzy es [MIT](LICENSE). La ventana usa [Slint](https://slint.dev) con la
[GPL-3.0](THIRD_PARTY_LICENSES/GPL-3.0.txt), así que `clipzy.exe`, que la incluye, se
distribuye con la GPL-3.0. Las demás librerías y las fuentes están en
[THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt).
