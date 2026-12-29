# SEP virtual en macOS Golden Gate

## Decisión de arquitectura

Para J473 conviene ampliar el SEP de Stambha. En la configuración alojada
que se ha examinado, QEMU ejecuta el entorno x86-64 y Stambha presenta
el SoC al invitado arm64. El dispositivo está implementado en
[`stela-soc`](src/sep.rs). Crear otro periférico PCI en
QEMU no conectaría a los controladores de macOS con ese segundo dispositivo.
La máquina [VMApple de QEMU](https://github.com/qemu/qemu/blob/master/docs/system/arm/vmapple.rst)
es otra plataforma. Portar el modelo a QEMU nativo requeriría proporcionar
allí el árbol de dispositivos, interrupciones, DMA y ciclo de vida equivalentes.

Esta evaluación distingue el código local en `272e3b7c6` de la imagen EFI
que arrancó la VM. Las pruebas del repositorio no acreditan qué revisión
exacta de cada módulo contiene una imagen instalada.

## Soporte de usuario añadido después del diagnóstico

El cambio `63aa662d1` añade la creación y la firma de referencias P-256 de
usuario de clase 10, tipo 4. La [política](src/sep/keystore/user_reference.rs)
exige una bolsa de claves vinculada que ya se haya desbloqueado en ese arranque.
Tras bloquear de nuevo la sesión, la clase 10 sigue disponible. El primer
desbloqueo vuelve a ser necesario al cargar la bolsa en otro arranque.
El modelo acepta la política predeterminada y un conjunto de permisos
explícitos incondicionales para uso de clave privada. No traduce las
condiciones de presencia, biometría o contraseña a permisos incondicionales.
La referencia autentica la política, la clase y la clave pública. Su raíz
depende del dispositivo, del usuario y de la bolsa. Las claves de usuario
no entran en la ruta de atestación del sistema.

La [prueba de macOS](../../guest/sep/CheckP256.swift) se ejecuta en una
sesión desbloqueada con `swift CheckP256.swift`. Prueba las dos políticas,
verifica una firma, rechaza un mensaje distinto y vuelve a firmar tras abrir
la referencia opaca. No almacena la referencia ni necesita una cuenta de Apple.

## Pruebas en Windows 11 y macOS 27.2.1

Se compiló `stela-boot` en modo release para `x86_64-unknown-uefi` con
`hosted-reims-graphics`. Se conservó la configuración de arranque J473 y el
disco del invitado. Reims-Go ejecutó las dos imágenes con 8192 MiB de RAM.
El ensayo de CryptoKit se ejecutó en línea mediante `swift -e`, con claves
temporales distintas para cada política.

En la primera imagen, la política predeterminada permitió crear, firmar,
rechazar el mensaje alterado y volver a firmar tras reabrir la clave.
Con `privateKeyUsage`, la creación devolvió `CryptoTokenKit -3`. El SEP
registró los cinco permisos en el orden `ock, odel, osgn, oa, okd`.
La revisión `3985c0c91` admite cualquier orden del conjunto interno y exige
que cada permiso aparezca una sola vez. Las pruebas de `stela-soc` pasaron
en debug y release, con 1766 aciertos, 79 omitidas y ningún fallo por modo.

La segunda imagen, `stambha-user-p256c.img`, arrancó el 27 de diciembre de
2026 a las 02:29 CET. Su SHA-256 es
`03477ae083c1642c46e98bb2fd30d0a2697050571ab3070b9a04076d9e47e9af`.

| Control en CryptoKit | Predeterminada | `privateKeyUsage` |
| --- | --- | --- |
| Creación | Correcta | Correcta |
| Firma válida para el mensaje original | Sí | Sí |
| Firma válida para otro mensaje | No | No |
| Segunda firma válida tras reabrir la referencia | Sí | Sí |

Hasta las 02:34:37 no hubo rechazos del constructor de clase 10, tipo 4.
Aparecieron nueve de clase 8, tipo 10, antes de pedir la prueba de App Store.
No se ha establecido una relación de estas solicitudes con ADI.

### Repetición del intento de App Store

El usuario volvió a recibir el error desconocido. Entre las 02:34:38 y las
02:37:51 CET del 27 de diciembre de 2026, el registro unificado filtrado
por `akd` y `adid` mostró 12 respuestas HTTP 200 al inicio, 12 éxitos de
`ADIProvisioningStart` y 12 fallos de `ADIProvisioningEnd` con `-43004`.
También hubo siete respuestas 503 al inicio y 38 fallos de
`ADIGetIDMSRouting` con `-45061`. Son eventos del sistema, incluidos posibles
reintentos automáticos. Los intervalos de las dos mediciones son distintos.

Desde el arranque hasta el fin de esa ventana solo se observaron 15 rechazos
`sks 0x22` de clase 8, tipo 10. Después de la ventana hubo también solicitudes
rechazadas de clase 10, tipo 0. Ninguna corresponde a la clase 10, tipo 4.
La reparación de la firma P-256 local es insuficiente para resolver el error.
Los resultados no identifican la comprobación que falla en ADI, ni demuestran
un rechazo de certificados por el servidor. No se modificó la autenticación.

## Capacidades y límites de la versión inicial

| Área | Evidencia disponible | Límite |
| --- | --- | --- |
| Transporte | [Montaje](../stela-runtime/src/machine/mount.rs) de rangos MMIO, líneas AIC y flujo DART del SEP. El buzón ASC usa el endpoint 0 y [tramas de 8 bytes](src/sep/message.rs) con servicio, etiqueta, operación, parámetro y dato. | J473 usa `iop-sep,ascwrap-v4` e `iop-nub,sep`. La interfaz auxiliar sigue sin modelar. |
| Arranque | [SEPROM y sepOS](src/sep/firmware.rs) implementan el protocolo del procesador principal. [sepOS](src/sep/os.rs) valida la memoria compartida, notifica actividad y anuncia nombres y capacidades. | Stambha aplica su propia política al contenedor. El mensaje de aceptación de IMG4 del controlador no prueba que se ejecute el firmware privado de Apple. |
| Servicios | `sks` atiende parte de AppleKeyStore, `scrd` los contextos y políticas de AppleCredentialManager, `pnon` BootPolicy y `xarm`/`xars` xART. Los búferes externos se transfieren por DMA. | Que se publique un servicio solo prueba el descubrimiento. Hay operaciones, formatos y políticas sin implementar. |
| Claves | [Raíces propias](src/sep/keys.rs) y derivación separada por finalidad mediante HMAC-SHA-256. Hay referencias P-256 de clase 13, firma de resúmenes y [firma local de referencias](src/sep/keystore/system_key.rs). | La firma relaciona dos claves de Stambha. No incluye certificados de fábrica. La [referencia P-384 de usuario](src/sep/keystore/user_reference.rs) solo implementa la creación de clase 10, tipo 7 con política predeterminada tras el primer desbloqueo. |
| Aleatoriedad | El [arranque](../stela-boot/src/entropy.rs) obtiene una semilla de 256 bits del RNG UEFI o de RDSEED/RDRAND con comprobaciones. [ChaCha20](../stela-crypto/src/random.rs) alimenta el modelo. La operación de control 54 devuelve 32 bits a XNU. | Se depende del anfitrión y del hipervisor. Un mensaje de resiembra de XNU no certifica el generador. La petición de autoprueba del SEP se rechaza. |

### Persistencia y seguridad

[El estado](src/sep/state.rs) se inicializa en un área
virgen de la partición de estado de la máquina. Las raíces se vinculan al
ECID. Sin partición hay un modo volátil. El [almacén de nonces](src/sep/store.rs)
autentica sus registros y [alterna dos bancos](src/sep/store/persist.rs)
para tolerar escrituras incompletas.

**La persistencia actual no ofrece confidencialidad frente al anfitrión.**
El registro de raíces lleva una suma de comprobación y guarda las raíces
sin cifrar en esa capa. Una copia íntegra del medio puede duplicar el estado
o retroceder ambos bancos. El ECID y la suma de comprobación no son secretos.
La memoria de Stambha tampoco tiene el aislamiento de un
[Secure Enclave físico](https://support.apple.com/guide/security/the-secure-enclave-sec59b0b31ff/web).

Para proteger datos en reposo, el siguiente paso es definir un proveedor
de claves por VM fuera de la imagen, con una clave de protección custodiada
por el sistema anfitrión o un TPM. El formato versionado debe cifrar y
autenticar las raíces mediante una biblioteca mantenida, vincularlas a la VM,
permitir una migración atómica y fallar sin regenerar claves al perder
el proveedor. Hay que distinguir restauración, clonación y migración.
Un clon independiente necesita aprovisionamiento propio y migración explícita
de datos. Cambiar las raíces bajo una instalación existente puede impedir
abrir sus claves. Para detectar retrocesos completos se necesita un contador
de confianza fuera de la instantánea. Una restauración también debe renovar
la entropía antes de generar más claves. Nada de ello aísla por sí solo
las operaciones de un administrador del anfitrión en ejecución.

### Confianza remota

Apple documenta que [iCloud en máquinas virtuales con Virtualization.framework](https://developer.apple.com/documentation/virtualization/using-icloud-with-macos-virtual-machines)
usa una identidad por VM derivada del Secure Enclave del Mac anfitrión en
la configuración admitida. En otro servicio, la
[atestación de dispositivos gestionados](https://support.apple.com/guide/security/managed-device-attestation-sec8a37b4cb2/web),
Apple emite certificados encadenados a una raíz de confianza de Apple.
Una clave local puede firmar correctamente sin tener esa procedencia.
Ninguno de esos dos documentos especifica los controles internos de
ADIProvisioningEnd en App Store. Tampoco establece que ese flujo use
la atestación de dispositivos gestionados.

## Diagnóstico inicial de App Store

En la VM de prueba, `sw_vers` informó macOS **27.2.1 (26B131)**.
El nombre de la VM hacía referencia a Tahoe. El kernel fue Darwin
27.2.0 y el modelo de arranque J473DEV. Se observó el intento del usuario
en App Store sin volver a enviar sus credenciales. La interfaz solo indicó
un error desconocido.

| Momento | Observación | Interpretación |
| --- | --- | --- |
| Arranque | RNG UEFI, estado del SEP en partición, `SEP/OS is alive`, endpoint de AppleCredentialManager habilitado y resiembra completada. | El invitado descubrió y usó el dispositivo virtual. |
| Antes del intento | El emulador ya indicaba comandos de keystore sin implementar, entre ellos `0x51` y `0x23`. | Un aviso genérico aparecía también durante el arranque. |
| 22:34:24.748 a 22:34:25.506 | El registro unificado de `akd` dio HTTP 200 para el inicio, éxito de `ADIProvisioningStart` y fallo de `ADIProvisioningEnd` con `-43004`. | La respuesta 200 solo corresponde al inicio. El registro no identifica la comprobación que falló al terminar. |
| 22:34:27 a 22:34:28 | Se repitió la secuencia 200, inicio correcto y `-43004`. | El fallo se reprodujo antes del primer 503 observado. |
| Desde aproximadamente las 22:34:32 | Se registraron nueve rechazos `sks 0x22`, operación `oc`, clase 10, tipo 4. El selector 43 de AppleSEPKeyStore dio `e00002bc` a `ctkd`. | CryptoTokenKit tiene una incompatibilidad local. El primer fallo ADI precedió a estos rechazos. |
| 22:37:54 a 22:37:58 | Más fallos de finalización con `-43004` sin nuevos rechazos de ese tipo en el puerto serie. | No se observó una relación uno a uno. |
| Aproximadamente 22:38:39 | Siete rechazos adicionales de clase 10, tipo 0, asociados a `secd`. | Son otra forma de solicitud y quedan fuera de la ventana del recuento. |

Entre las 22:34 y las 22:38 del 26 de diciembre de 2026 (CET), el registro
unificado mostró **21** respuestas 200 de inicio, **21** inicios correctos,
**21** fallos de finalización con `-43004` y **25** respuestas 503 al inicio.
También se contaron 92 errores `-45061` en `ADIGetIDMSRouting`, algunos
anteriores al primer inicio correcto. Son eventos del sistema y pueden incluir
reintentos de varios clientes. Los 503 por sí solos
no identifican una política de limitación. Varios registros pueden envolver
el mismo error, de modo que contar las menciones de `-43004` lo sobredimensiona.

El recuento se puede repetir mientras macOS conserve ese intervalo de
registro. Este filtro solo muestra nombres de operaciones y resultados.

```sh
/usr/bin/log show --start '2026-12-26 22:34:00' --end '2026-12-26 22:38:00' \
  --info --style compact --predicate 'process=="akd" or process=="adid"' |
  grep -Eio 'ADIProvisioningStart succeeded|ADIProvisioningEnd failed[.] Error: -[0-9]+|ADIGetIDMSRouting failed.? Error: -[0-9]+|Start provisioning response code: [0-9]+' |
  sort | uniq -c
```

Se contrastaron los PID del controlador con el nombre y la hora de inicio
de los procesos de la misma sesión. Las horas del puerto serie corresponden
a la recepción en el anfitrión, con sondeo de un segundo y posible retardo
de búfer. Las de `akd` son del reloj del invitado. El controlador y el SEP
tienen espacios de numeración diferentes. El selector decimal 43 no identifica
el comando SEP `0x43`. Algunas negativas solo se registran una vez por comando.
La ausencia de un aviso no demuestra que no hubiera llamadas.

**Conclusión causal.** La hipótesis de ausencia total del dispositivo
queda descartada en esta ejecución. Sigue abierta una dependencia indirecta
de una función incompleta o de estado previo. No se encontró una definición
pública de Apple que traduzca `-43004` a un fallo SEP o a un rechazo de
certificación. Un [informe independiente en iOS](https://github.com/akshaynexus/OneiOS/blob/main/docs/userland.md)
describe una secuencia similar. No permite atribuir la misma causa a macOS.
Falta identificar la primera operación fallida entre el inicio correcto y
la devolución de ADI, incluidos los resultados locales de `adid` y del
intercambio de finalización.

## Pruebas que se pueden repetir sin cuenta

En el repositorio, con la cadena de Rust y las dependencias disponibles,
las pruebas se ejecutan sin la VM ni los discos del usuario.

```sh
cargo test --locked --offline --release -p stela-soc --lib
cargo test --locked --offline -p stela-runtime --lib
```

La ejecución local pasó 1761 pruebas de `stela-soc` y 370 de
`stela-runtime`. Se omitieron 79 y 1 respectivamente. Dentro de la primera
suite, 196 pruebas de `sep::` pasaron y cinco quedaron sin ejecutar por
depender de binarios de referencia o de OpenSSL en una ruta Unix. También
pasó la prueba de máquina que llega a la notificación de sepOS activo
desde MMIO. La [prueba de identidad persistente](src/sep/os/tests.rs)
lee la clave pública por DMA, reconstruye sepOS desde un disco de RAM sin
volver a generar raíces y comprueba que otro disco aprovisionado de forma
independiente con el mismo ECID de prueba da una identidad distinta.
No simula la copia de un disco ya aprovisionado.

Dentro de macOS, ejecutar con Swift el siguiente ensayo de
[creación P-256](https://developer.apple.com/documentation/cryptokit/secureenclave/p256/signing/privatekey/init%28compactrepresentable%3Aaccesscontrol%3Aauthenticationcontext%3A%29).
Emplea claves temporales, sin exportar ni imprimir el material de clave.

```swift
import Foundation
import CryptoKit

let message = Data([1])
print(SecureEnclave.isAvailable)
do {
    let key = try SecureEnclave.P256.Signing.PrivateKey()
    print("created")
    let signature = try key.signature(for: message)
    print(key.publicKey.isValidSignature(signature, for: message))
} catch {
    let failure = error as NSError
    print(failure.domain, failure.code)
}

let software = P256.Signing.PrivateKey()
let signature = try software.signature(for: message)
print(software.publicKey.isValidSignature(signature, for: message),
      software.publicKey.isValidSignature(signature, for: Data([2])))
```

En 26B131, ejecutado en dos invocaciones, se obtuvo `true` para la
disponibilidad y después `CryptoTokenKit -3` **antes de crear la clave**.
El control de software dio `true false`. No se llegó a probar la firma con
el SEP desde CryptoKit. Al mismo tiempo el puerto serie informó del selector
43 en `ctkd` y del rechazo de `oc` de clase 10, tipo 4 por esperar P-384.
El campo `ed` tenía 20 bytes en el ensayo. En los nueve rechazos anteriores
de tipo 4 tenía 60 bytes y el motivo era un parámetro de usuario inesperado.
Que el tipo coincida no permite equiparar las políticas ni los solicitantes.

## Solicitudes de clase 8 y clase 10 en 26B131

Con la imagen anterior, el PID del selector 43 correspondía a `ctkd` para
la clase 8 y a `secd` para la clase 10 de tipo 0. Se compararon solicitudes
de creación con claves temporales en la misma sesión de macOS.

| API del invitado | Clase | Tipo observado |
| --- | --- | --- |
| Security, tipo 109, Kyber‑768, accesibilidad `dk` | 8 | 9 |
| Security, tipo 109, Kyber‑1024, accesibilidad `dk` | 8 | 10 |
| CryptoKit, SecureEnclave.MLKEM768, desbloqueada en este dispositivo | 9 | 13 |
| CryptoKit, SecureEnclave.MLKEM1024, desbloqueada en este dispositivo | 9 | 14 |

La [prueba de Kyber](../../guest/sep/CheckKyber.swift) solo examina la
longitud de la parte pública. Falló en el firmware anterior. Los mensajes
de `KyberObjCAdapter` de `identityservicesd` fueron una pista para elegir
las pruebas. La correspondencia se verificó con los constructores locales.

La implementación `d3dcf0be7` cubre clase 8 tipo 10 y clase 10 tipo 0 con
`dacl` incondicional. La primera usa la variante Kyber‑1024 de libcrux.
El tipo 0 se modela como referencia simétrica para proteger claves de
elemento de 32 bytes mediante AES‑256‑GCM. Esta interpretación concuerda con
el uso de `key_type_sym` en [SecDbKeychainItemV7](https://github.com/apple-oss-distributions/Security/blob/main/keychain/securityd/SecDbKeychainItemV7.m).
Se exigen la bolsa vinculada y el primer desbloqueo en ambos casos. Esto
restringe la disponibilidad de clase 8 antes del primer desbloqueo. No se
conceden políticas condicionadas ni grupos no implementados.

En Windows se probaron la encapsulación y desencapsulación, la protección
y recuperación de claves de elemento, el rechazo de alteraciones y la
separación por bolsa. La comprobación de cada operación desde macOS requiere
que el invitado la solicite con un formato reconocido.

La compilación UEFI con Rust 1.99.1 falló durante la optimización con
`STATUS_INTEGER_DIVIDE_BY_ZERO`. Los scripts de libcrux activaban SIMD256
automáticamente en x86-64. La configuración de `b7662feb5` selecciona el
código portátil y permitió compilar con el perfil release habitual. Pasaron
1770 pruebas del SoC, 205 de ellas del SEP, con 79 omitidas. La imagen
`stambha-user-ky4.img` arrancó a las 03:05 CET del 27 de diciembre con
8192 MiB. SHA-256 de la imagen
`9ed521f5d0777a6828ce5d9e61f1e3edbaf438372dee87af56f5d3d3cd2b26dd`.

Con este firmware, la prueba en línea equivalente a `CheckKyber.swift`
devolvió `Kyber1024 public bytes 1568`. Hasta las 03:11:27 CET no aparecieron
rechazos de `sks 0x22` ni fallos del selector 43. El alta de una referencia
y la lectura de la parte pública son comprobaciones distintas de la
desencapsulación de mensajes.

### Resultado de App Store con el nuevo firmware

El usuario confirmó el mismo error desconocido. De 03:11:27 a 03:14:32 CET,
`akd` y `adid` registraron siete respuestas HTTP 200 al inicio, siete éxitos
de `ADIProvisioningStart`, siete fallos de `ADIProvisioningEnd` con `-43004`,
dos respuestas 503 al inicio y 18 fallos de `ADIGetIDMSRouting` con
`-45061`. Estos recuentos incluyen reintentos del sistema. El puerto serie
no mostró ningún rechazo de `sks 0x22` ni fallo del selector 43 desde el
arranque hasta las 03:17:26. Dos fallos del selector 49 correspondían a
`sharingd`. Se observó el comando 0x27 sin implementar junto a ellos.

La traza de rechazos no confirma si `secd` solicitó el tipo 0 en esta
sesión. Una prueba adicional de IPC sintético para `sks 0x22` completó
creación, cifrado, recarga de la bolsa y descifrado solo tras desbloquearla
(1771 pruebas activas en debug, 79 omitidas). No confirma el formato de
todas las llamadas posteriores de macOS. El experimento demuestra que
el error ADI puede ocurrir sin los rechazos investigados. No identifica
el control que falla ni demuestra una exigencia de certificación remota.

## Relación entre el enrutamiento y la finalización de ADI

Los días 26, 27 y 28 de diciembre de 2026 se contaron eventos de `akd` y `adid` en la
VM de macOS 27.2.1 sobre Windows 11. El filtro separa mensajes de operación
y errores anidados para no sumar varias veces un mismo fallo. Las ventanas
están en hora local CET. Incluyen reintentos automáticos de varios clientes.

| Imagen y ventana | Routing −45061 | HTTP 200 | HTTP 503 | Start correcto | End −43004 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Inicial, 26 de 22:34:00 a 22:38:00 | 92 | 21 | 25 | 21 | 21 |
| p256c, 27 de 02:34:38 a 02:37:51 | 38 | 12 | 7 | 12 | 12 |
| ky4, 27 de 03:05:29 a 03:11:27, antes del intento | 42 | 13 | 8 | 13 | 13 |
| ky4, 27 de 03:11:27 a 03:14:32, intento en App Store | 18 | 7 | 2 | 7 | 7 |
| ky4, 27 de 03:14:33 a 03:21:30, después del intento | 12 | 2 | 4 | 2 | 2 |
| ky4, 28 de 00:12:45 a 00:15:45, nuevo arranque sin pedir otro inicio | 14 | 5 | 2 | 5 | 5 |
| ky4, 28 de 00:15:45 a 00:19:00, continuación | 60 | 17 | 13 | 17 | 17 |
| **Total** | **276** | **77** | **61** | **77** | **77** |

En los intervalos cortos se observaron dos mensajes `ADIGetIDMSRouting failed! Error: -45061` antes de cada respuesta de inicio. Esto describe
el orden del registro. No permite atribuir los mensajes al mismo cliente,
contar solicitudes de red de enrutamiento ni identificar reintentos del usuario.
No se usan identificadores de transacción ni datos de cuenta.

En la ventana de App Store del día 27, a las 03:11:38.541 y 03:11:39.107
falló el enrutamiento. A las 03:12:25.950 llegó HTTP 200, a las 03:12:26.034
se confirmó el inicio y a las 03:12:26.578 falló la finalización. Los 503
llegaron a partir de las 03:14:10.370. En las líneas con un error subyacente
de ADI, nueve menciones de `-45061` coincidieron con `AKAnisetteError -8025`
y 22 de `-43004` con `-8004`. Esas menciones se excluyeron del recuento.

El patrón es compatible con que falte un estado de aprovisionamiento utilizable.
El fallo de enrutamiento precede tanto a respuestas 200 como a 503.
La finalización falla incluso tras un inicio correcto. Los registros no
indican qué comprobación falla ni prueban una denegación de certificación,
un problema de DNS, la pérdida de un archivo o un defecto concreto de SEP.
Se conservó la configuración de la VM, sin borrar datos de aprovisionamiento
ni reemplazar autenticación o identidades.

### Revisión de la comunidad

Se revisaron los 200 commits más recientes de la rama principal hasta
[`e574809a0`](https://github.com/garvitsurana271/stambha/commit/e574809a00fc263529fba430c65b85fd97c02cd8),
el historial del SEP, títulos y descripciones de 125 PR y 64 incidencias,
comentarios relevantes y las ramas y últimos 30 commits de la rama por
defecto de 14 forks seleccionados entre los 90 visibles en la API.
No se encontró un arreglo reproducible para los dos códigos en esa muestra.

- El [mantenedor de Stambha](https://github.com/garvitsurana271/stambha/issues/142#issuecomment-7908952804)
  confirmó el 21 de diciembre que el inicio de sesión seguía sin funcionar.
- La [PR 127](https://github.com/garvitsurana271/stambha/pull/127) aborda
  contraseñas locales y ya se había incorporado en `7fda0c6d9`. La
  [PR 105](https://github.com/garvitsurana271/stambha/pull/105) trata
  de las actualizaciones de macOS y BootPolicy.
- [Reims-Go 326](https://github.com/Nwflower/Reims-Go/issues/326#issuecomment-7888377765)
  menciona la atestación al hablar de ARM64. El comentario no documenta
  el significado de `-43004` ni una traza que lo atribuya a esa causa.

### Reproducción sin iniciar sesión

Desde el repositorio en el invitado, ejecutar mientras macOS conserve
el intervalo. El [script](../../guest/sep/adi.sh) usa el registro local y
[awk](../../guest/sep/adi.awk). No guarda el registro ni envía peticiones.

```sh
bash guest/sep/adi.sh '2026-12-28 00:12:45' '2026-12-28 00:15:45'
bash guest/sep/test-adi.sh
```

`afterRouting` cuenta respuestas 200 y 503, respectivamente, precedidas
por al menos un fallo de enrutamiento desde la respuesta anterior.
`twoRoutesBeforeResponse` exige exactamente dos. `triples` cuenta secuencias
200, inicio correcto y finalización con −43004. `gaps` avisa de secuencias
incompletas o intercaladas. Un cero no garantiza que macOS conserve todos
los mensajes. Se comprobó la hora de cada línea en macOS con un filtro independiente y se aplicó el mismo intervalo semiabierto en awk.
Al consultar el registro en vivo hasta las 00:15:45 se observaron líneas de las 00:19.
El filtro adicional descarta los registros fuera de ventana.
Esto corrige los recuentos iniciales de 90 y 36 fallos de enrutamiento, que pasan a 42 y 14.

### Errores de identidad virtual en Golden Gate

Se repitió el recuento en Terminal con log show y awk, sin leer argumentos
privados. Se contaron entradas de nivel E de akd con categoría
`[com.apple.AppleVirtualPlatform:Identity]` en formato compacto.

| Intervalo local | HTTP 200 | HTTP 503 | Secuencias 200 → Start → −43004 con dos errores de identidad entre Start y End |
| --- | ---: | ---: | ---: |
| 27 dic 03:11:27–03:14:32 | 7 | 2 | 7 |
| 28 dic 00:15:45–00:19:00 | 17 | 13 | 17 |

En las 39 respuestas hubo cuatro entradas de identidad entre el segundo
−45061 y la respuesta HTTP de inicio (`fourIdentityErrorsAfterRoutingPair`).
Las 24 secuencias completas tuvieron otras dos (`identityErrorsPerTriple`).
`outsideStartEnd` incluye las entradas previas a la respuesta y cualquier
otra entrada fuera de un Start reconocido tras HTTP 200. La agrupación
es temporal y puede mezclar clientes. Un 503 corta el flujo antes de End,
por lo que no sirve de control de finalización correcta.

En la muestra de las 03:12:26, akd registró ambas entradas a las .041,
adid registró A6 y A7 a las .549 y akd registró el fallo de End a las .578.
Los argumentos de AVPIdentity aparecen como privados. No hay un End
correcto para comparar ni un código público que identifique la propiedad
ausente. Tampoco se puede deducir un rechazo de certificación a partir
del HTTP de inicio. [Apple documenta la identidad de VM para iCloud](https://developer.apple.com/documentation/virtualization/using-icloud-with-macos-virtual-machines)
derivada del Secure Enclave del anfitrión Apple silicon. Esa descripción
no identifica los requisitos de ADI para App Store en este PC.

### Plataforma observada en Golden Gate 27.2.1 (26B131)

Ejecutar `bash guest/sep/platform.sh` en el invitado. La prueba consulta el
sistema actual, no el nombre del directorio de Reims-Go. Los recuentos
de clases IOKit no identifican por sí solos el paquete que las implementa.

* `kern.hv_vmm_present=1`, raíz J473DEV, un AppleARMPE activo y cero
  AppleVirtualPlatformARMPE. AppleKeyStore, AppleCredentialManager, BootPolicy
  y AppleSEPManager tienen una instancia activa cada uno.
* `localIdentity 1` comprueba la composición de los campos de /chosen que
  escribe stela-loader en apply_identity. No comprueba la procedencia de
  la clave del anfitrión, la persistencia ni la aceptación en un servidor.
* El Info.plist de AppleVirtualPlatform.kext requiere IOPlatformExpertDevice
  con IONameMatch AppleVirtualPlatformARM para AppleVirtualPlatformARMPE.
  El servicio activo indica AppleARM. El perfil Mac14,3 de Stambha arranca
  con un controlador de plataforma distinto. Cambiar solo el nombre del
  proveedor no implementaría los dispositivos que espera el controlador.
* El registro JSON identifica AppleVirtualPlatform.framework y la plantilla
  `AVPIdentity: %s:%d: %@`. Los argumentos permanecen privados. En
  [otro sistema](https://github.com/actions/runner-images/issues/10925)
  se publicó un error explícito de búsqueda de AppleVirtualPlatformARMPE.
  La coincidencia de categoría no confirma que sea el mismo error aquí.

## Comprobaciones pendientes

1. Probar la desencapsulación y el ciclo de vida de un elemento temporal del llavero desde macOS.
2. Comprobar la persistencia tras reiniciar el invitado con una referencia
   de prueba. Los ensayos de recarga de la bolsa en Rust y la reapertura
   en un único proceso de macOS cubren partes distintas de esa prueba.
3. Medir por servicio, operación y resultado con marcas de tiempo monotónicas.
   Evitar `--sep-observe` en sesiones reales. El [diario detallado](src/sep/observe.rs)
   puede recoger hasta 4096 bytes del búfer de entrada. No recopilar cuerpos,
   identificadores de cuenta, certificados, material de claves ni códigos de acceso.
4. Cuando funcionen los ensayos locales, comparar dos ejecuciones con el mismo
   estado inicial y una única diferencia funcional. Separar el control local
   de la comprobación en línea. Buscar en una reproducción autorizada si
   cambia el primer fallo ADI junto con la operación concreta del SEP.
   Ante 503, interrumpir los intentos y respetar los tiempos de espera.
   Una VM admitida por Apple con identidad propia puede servir de referencia
   de comportamiento, pero cambiar de plataforma modifica varias variables.
   No transferir identidades, claves o registros de aprovisionamiento.
