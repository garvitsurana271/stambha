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

### Dependencias de AppleVirtualPlatform en 26B131

Se consultaron las personalidades de IOKit con
`plutil -p /System/Library/Extensions/AppleVirtualPlatform.kext/Contents/Info.plist`.
Cada fila describe coincidencias de controladores de esta compilación.
El manifiesto no especifica el protocolo de mensajes ni qué clases invoca ADI.

| Clase | Proveedor o coincidencia | Instancias activas en J473DEV |
| --- | --- | ---: |
| AppleVirtualPlatformARMPE | IOPlatformExpertDevice, AppleVirtualPlatformARM | 0 |
| AppleVirtualPlatformHostInfo | AppleVirtualPlatformARMPE | 0 |
| AppleVirtualPlatformPCIE | AppleARMIODevice, pcie,vmapple1 | 0 |
| AppleVirtIOPCITransport | IOPCIDevice | 0 |
| AppleVirtualPlatformIdentityVirtioMessenger | AppleVirtIOTransport | 0 |
| AppleVirtualPlatformIdentityService | AppleVirtualPlatformIdentityMessenger | 0 |
| AppleVirtualPlatformProvisioningMessenger | AppleVirtIOTransport | 0 |
| AppleVirtualPlatformProvisioningService | AppleVirtualPlatformProvisioningMessenger | 0 |

El invitado tampoco registró IOPCIDevice ni AppleVirtIOTransport. El nodo
apcie de IODeviceTree conservaba name, device_type y reg sin compatible.
Esto concuerda con [hide_unmodeled](../stela-loader/src/devices.rs), que
el cargador aplica antes de entregar el árbol al invitado. El controlador
PCI del anfitrión x86 no proporciona por sí mismo un bus al SoC emulado.
Conservar compatible sin implementar el controlador expondría registros
sin respaldo a macOS. El perfil J473DEV sigue sin cambios.

La ausencia de HostInfo y la de los servicios VirtIO son observaciones
distintas. Ninguna demuestra qué generó los mensajes privados de AVPIdentity.
La prueba de clases no valida transacciones, credenciales ni confianza remota.

### Transporte de ensayo en stela-soc

[virtio_pci](src/virtio_pci.rs) implementa el lado dispositivo de una
función PCI moderna siguiendo un subconjunto de [Virtio 1.2](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html).
Incluye configuración PCI, BAR0, negociación VERSION_1, una cola dividida
de hasta 64 entradas, notificación e INTx. Admite como máximo un segmento
de lectura seguido de uno de escritura por petición. Los accesos DMA
requieren una ventana ya traducida y exclusiva. El eco de prueba solo
existe en los [tests](src/virtio_pci/tests.rs).

El [puente de prueba](src/virtio_pci/bridge.rs) admite una función en
00:00.0, configuración ECAM, acceso por BAR0 y una línea INTx dedicada.
El puerto DMA de Stambha traduce una ventana exclusiva de 4096 bytes por
flujo. El productor debe permanecer detenido durante la transferencia.
El puente comprueba los permisos, publica el índice de completados al
final y exige reiniciar el dispositivo si la operación falla.

La opción de firmware `virtio-pci-probe` ejecuta una
[autoprueba aislada](src/virtio_pci/bridge/probe.rs) tras inicializar el
asignador. El modelo DART T8110 recorre dos niveles de tablas en el flujo
1. La dirección de E/S 0x02004000 se traduce a 0x800008000 de la RAM de
ensayo. El dispositivo recibe cuatro bytes y contesta otros cuatro. El
ensayo comprueba el anillo de completados y los dos flancos en la entrada
del registro de interrupciones de Stambha. La línea y las direcciones
solo pertenecen al ensayo. No se toca la memoria de macOS.

El perfil J473DEV aún no publica esta función en el árbol de dispositivos.
Queda modelar el controlador de puerto de la placa, sus registros de
energía y enlace, las ventanas salientes y el mapa de flujos y líneas
reales. Las coincidencias del Info.plist no especifican las colas, los
mensajes, los estados de error ni la autoridad que respalda cada servicio.
No se anuncian servicios de identidad o aprovisionamiento a macOS.

Para repetir el ensayo independiente desde la raíz en Windows:

```powershell
cargo test --locked --release -p stela-soc --lib virtio_pci
cargo check --locked -p stela-soc --no-default-features --target x86_64-unknown-uefi
cargo build --locked --release --manifest-path crates/stela-boot/Cargo.toml --target x86_64-unknown-uefi --features hosted-reims-graphics,virtio-pci-probe
```

En Windows 11 pasaron las siete pruebas de `virtio_pci`, incluido el
rechazo de un flujo incorrecto y el bloqueo tras un fallo de DMA.
El 28 de diciembre, la VM de Golden Gate arrancó con 8192 MiB y la
imagen `stambha-pci-probe-v1.img`. Antes de Darwin 27.2.0 se registró
`STELA PCI PROBE isolated ECAM+DART+VirtIO+INTx Ok(())`. Este resultado
solo valida la ruta de ensayo en UEFI. No acredita enumeración PCI en
IOKit, entrega de una IRQ a XNU ni cambios en el aprovisionamiento ADI.

Tras iniciar sesión local en 27.2.1 (26B131), IOKit seguía mostrando
cero instancias activas de IOPCIDevice y AppleVirtIOTransport. Entre
01:43:00 y 01:46:38 del 28 de diciembre, akd registró tres respuestas
de inicio HTTP 200, dos 503, tres finales con −43004 y ningún final
correcto. Fue actividad en segundo plano. No se repitió el inicio de
sesión del App Store ni se ensayó un canal de identidad operativo.

### Ensayo de enumeración PCIe con J473DEV

La opción de firmware `j473-pcie` activa la autoprueba anterior y un
[controlador experimental](src/virtio_pci/bridge/j473.rs) en el bus de
dispositivos de la máquina. En la compilación 26B131, la personalidad
AppleT8112PCIe del invitado busca un AppleARMIODevice con IONameMatch
`apcie,t8112`. Se repone esa propiedad en /arm-io/apcie solo al reconocer
las bases de configuración, controlador y puerto 0 y los cuatro vectores.
La opción está desactivada de forma predeterminada.

El mapa sigue el árbol de Golden Gate y se contrastó con
[t8112.dtsi](https://github.com/torvalds/linux/blob/master/arch/arm64/boot/dts/apple/t8112.dtsi)
y [pcie-apple.c](https://github.com/torvalds/linux/blob/master/drivers/pci/controller/pcie-apple.c).
El modelo ofrece una cabecera de puente sintética en el bus cero,
una función de ensayo VirtIO 1af4:107f detrás del puerto 0 y una ventana
de memoria de 32 bits desde 0x6c0000000 hacia 0xc0000000 en PCI. Los
registros de ajuste sin semántica conocida conservan los bits escritos.
No se simulan las características eléctricas del enlace.

Hasta la imagen 10, la función permite comprobar la enumeración y los registros comunes.
No hay backend de servicio ni cola conectada a la RAM del invitado.
Las transacciones de datos por DART siguen limitadas al ensayo privado.
El registro serie cuenta accesos por dirección y sentido sin contenido.

La primera imagen se detuvo durante la colocación por solapamiento de
regiones, antes de XNU. La segunda deja la región de tejido AXI a su
modelo original y conserva los propietarios de los bancos auxiliares.
El espacio ECAM y la ventana saliente requieren regiones libres.

La segunda imagen inició AppleEmbeddedPCIE pero XNU agotó el tiempo
de espera en el puerto wlan. El árbol original de 26B131 describe tres
puentes y tres DART PCIe. Sus mappers carecen de reg y las funciones de
los puentes solicitan SID dinámicos. La tercera imagen intentó activar
esos mappers como estáticos y el validador del cargador rechazó la
configuración antes de XNU. Se mantienen los tres DART y los puentes
sin publicar los mappers de los periféricos ausentes. El puerto 0 pasa a
activación automática porque su función de ensayo no tiene controlador WLAN.

En la cuarta imagen, XNU inició los tres puentes y esperó en 0x680080000
hasta agotar el tiempo. El reloj común del PHY requiere los mismos acuses
que los carriles individuales, como documenta
[m1n1](https://github.com/AsahiLinux/m1n1/blob/main/src/pcie.c).
Tras implementarlos, la quinta imagen alcanzó ECAM. El controlador leyó
0x69000006c y se detuvo en setMaximumLinkSpeed al obtener un límite cero.
Se completaron los campos de velocidad de PCI Express para un enlace
x1 Gen1, incluida la máscara de velocidades de Link Capabilities 2.

Las imágenes 6 y 7 superaron la lectura de velocidad pero XNU agotó el
tiempo de espera de apcie (60 s). En la séptima se implementaron la
máscara directa, el estado pendiente con borrado al escribir un uno y
la interrupción de cambio de enlace del puerto 0 hacia AIC 781. La prueba
local comprueba la entrega al desactivar la máscara y la retirada tras
el acuse. En la VM, la última lectura registrada fue 0x682010030, en
el banco auxiliar del puerto 1. No se observó acceso a la función VirtIO.

La octava imagen conserva el mapa físico de cuatro puertos y publica
solo el puente 0 y su proveedor DART en el árbol preparado. Se retiran
las ramas de USB y Ethernet sin pareja de enlace y sus referencias en
el inventario de preparación. Las pruebas desde la quinta imagen usan
capas QCOW2 independientes sobre system.raw con 8 GiB de RAM.

Con la octava imagen, IOPCIConfigurator terminó con cinco puentes y un
dispositivo. La traza incluye la lectura del identificador en 0x690100000
(01:00.0), el recorrido de capacidades y el dimensionamiento de los BAR.
Después AppleEmbeddedPCIE se detuvo con Invalid timeout mem offs
(0x21e8, 0x21ec). En el árbol de 26B131, mem-io-timeout de wlan y
bluetooth-pcie especifica exactamente ese intervalo de cuatro bytes,
fuera de BAR0 de VirtIO (4096 bytes). La novena imagen conserva las
rutas y referencias de las ranuras, omite ese intervalo específico de
las radios y solo responde en ECAM por el puente con proveedor activo.

La novena imagen terminó la configuración con dos puentes y un dispositivo,
sin el error de intervalo. A los 60 s de espera en wlan se produjo un
kernel panic. En la décima, el árbol describe una sola función pci1af4,107f
en la dirección original de la función cero. De la ranura se conservan
el tipo, la dirección y el formato de celdas. La función de prueba carece
de los ajustes de energía, referencias DMA y rangos de espera de las radios.

Resultado de la imagen 10 con Golden Gate 27.2.1 (26B131), 8 GiB y
una capa temporal nueva. La consola serie mostró `apcie[0:pci1af4,107f]`,
lecturas de ECAM en 0x690100000 y `PCI configuration end, bridges 2, devices 1`.
Tras entrar en el escritorio se ejecutaron estas consultas locales.

```sh
sw_vers
ioreg -r -c IOPCIDevice -d 1
ioreg -r -c IOPCIDevice -d 1 -l | grep -E '"(vendor-id|device-id)"'
```

IORegistry mostró el puente 1234:4730 y la función 1af4:107f como
`IOPCIDevice`, ambos `registered, matched, active, busy 0`. La lectura de
vendor-id y device-id corroboró los identificadores independientemente
del nombre del nodo. Esto valida la enumeración. Quedan fuera del ensayo
el enlace de un controlador de servicio, la transferencia de datos con
el invitado y el aprovisionamiento ADI.

### Cola de identidad local en J473DEV (imagen 11)

Con `j473-pcie`, la imagen 11 sustituye la función de ensayo 1af4:107f
por la función PCI 106b:1a0c indicada en IOPCIPrimaryMatch e
IOVirtIOPrimaryMatch de AppleVirtualPlatformIdentityVirtioMessenger
y su transporte en 26B131. Aprovisionamiento tiene otra coincidencia,
106b:1a11, que aquí no se publica. Los identificadores seleccionan
controladores y no contienen credenciales.

La [cola dividida](src/virtio_pci/live.rs) admite hasta 64 descriptores
y 4096 bytes por sentido y petición. Se requiere una sola entrada RID2SID
válida para el solicitante, bus mastering habilitado y traducción en el
DART del puerto 0. La tabla y las señales INTx siguen el modelo de
[pcie-apple.c](https://github.com/torvalds/linux/blob/master/drivers/pci/controller/pcie-apple.c).
El dispositivo publica el índice de completados al final. Un fallo de DMA
requiere restablecer la función. La autoprueba UEFI usa la misma ruta
con memoria privada, una identidad de prueba y una respuesta fragmentada.

El protocolo local de Stambha reconoce los ocho bytes 53 56 49 44 01 00
00 00 y devuelve esa cabecera y 32 bytes de SHA-256 sobre el dominio
`stambha/local-platform/v1` terminado en cero y el ECID virtual en little
endian. Solo identifica instalaciones con ECID propio y distinto de cero.
Clonar ese valor repite el identificador. No es secreto ni prueba posesión
de claves. Una petición desconocida, un ECID ausente o un búfer insuficiente
producen una respuesta de longitud cero. No se conoce una correspondencia
de este mensaje local con el protocolo de Apple.

En Windows pasaron las 13 pruebas de virtio_pci con j473-pcie. En la VM
de 8 GiB con una capa QCOW2 nueva, el firmware indicó
`STELA J473 isolated identity queue Ok(())`. Golden Gate llegó al escritorio.
IORegistry mostró pci106b,1a0c con 4096 bytes asignados y sin transporte
VirtIO asociado. No se observó tráfico de identidad del invitado.

En el IPSW UniversalMac 27.2.1 26B131, BuildManifest.plist asigna
kernelcache.release.mac14g a j473ap y kernelcache.release.vma2 a
vma2macosap. Al enumerar LC_FILESET_ENTRY, mac14g tenía 349 entradas y
carecía de com.apple.driver.AppleVirtIO y com.apple.driver.AppleVirtualPlatform.
Ambos paquetes figuraban entre las 216 entradas de vma2. Los UUID de
`sysctl kern.uuid` y de AppleT8112PCIe en `kmutil showloaded` coincidieron
con los de mac14g. Los dos paquetes ausentes tampoco aparecían cargados
en la VM, aunque sus manifiestos estaban en /System/Library/Extensions.

El 28 de diciembre, entre las 17:21:45 y las 17:23:57 del invitado,
las diez últimas líneas ADIProvisioningEnd de akd y adid en la consulta
de ocho minutos incluían -43004. Son líneas de registro, no un recuento
de intentos de inicio de sesión. No se atribuye el fallo a una condición
de certificación ni a la falta del transporte solo por esta coincidencia.

### VMA2 y PCI directo en Golden Gate (imagen 12)

El BuildManifest de 26B131 describe vma2macosap con chip 0xFE00 y placa
0x20. Su árbol declara VirtualMac2,1 y AppleVirtualPlatformARM, 32 nodos
de CPU antes de la preparación, PSCI y un GICv3. No contiene el puerto
apcie, los DART PCIe o el AIC de J473DEV. El [controlador VMA2](src/virtio_pci/bridge/vma2.rs)
valida el árbol y traduce las direcciones de arm-io a direcciones físicas.
Se contrastaron ECAM y el distribuidor con el
[modelo VMApple de QEMU](https://github.com/qemu/qemu/blob/master/hw/vmapple/vmapple.c).
La longitud de la ventana PCI se toma del árbol local de 26B131.

| Recurso | Base física | Tamaño |
|---|---:|---:|
| Distribuidor GIC | 0x10000000 | 0x10000 |
| Redistribuidores GIC | 0x10010000 | 0x400000 |
| Marco MSI | 0x1fff0000 | 0x10000 |
| ECAM | 0x40000000 | 0x10000000 |
| Memoria PCI | 0x50000000 | 0x2fff0000 |

Para repetir la prueba, extraer el contenido dtre descomprimido de
`Firmware/all_flash/DeviceTree.vma2macosap.im4p` del IPSW local. En esta
compilación el ADT ocupa 61212 bytes. Guardarlo en `EFI/stela/vma2.adt`
del medio de ensayo, sin cambiar la ruta de arranque del sistema instalado.
Asignar a `STELA_TEST_VMA2_ADT` la ruta local del ADT para que las pruebas
usen también el árbol real además del sintético.

```sh
cargo test --locked --release -p stela-soc --lib virtio_pci --features j473-pcie,vma2-pcie
cargo build --locked --release --manifest-path crates/stela-boot/Cargo.toml --target x86_64-unknown-uefi --features hosted-reims-graphics,j473-pcie,vma2-probe
```

Pasaron 16 pruebas. En la VM de 8 GiB, UEFI informó
`STELA VMA2 isolated ECAM=0x40000000 GICD=0x10000000 PCI+VirtIO+INTx Ok(())`.
La autoprueba enumera una función en 00:00.0, asigna BAR0, programa la
cola mediante accesos de 64 bits, comprueba la respuesta local y observa
la activación y retirada de INTA (INTID 64) en la salida del dispositivo.
Solo usa un bus y RAM privados. No entrega la interrupción a una CPU.

El lector de placas físicas `stela_soc_data::board::board` rechazó ese
ADT original por falta de `/product/product-soc-name`. Su tipo Board
también presupone UART Samsung, watchdog y AIC. Hace falta una ruta
de arranque para el conjunto VMA2 que conecte GICv3, PSCI, PL011,
almacenamiento virtual y la selección del núcleo correspondiente.
El arranque posterior a la autoprueba sigue siendo J473DEV con mac14g.
La imagen no sustituye el núcleo ni la identidad instalada.

En el escritorio, `sysctl hw.model kern.uuid` confirmó Mac14,3 y el mismo
UUID de mac14g. IORegistry contó cero instancias de AppleVirtIOTransport.
La consulta de akd con `log show --last boot --info` encontró siete líneas
ADIProvisioningEnd con -43004, de 17:45:12 a 17:45:44 el 28 de diciembre.
No se introdujeron credenciales del App Store. El resultado corresponde
a J473DEV y deja pendiente la comprobación bajo un núcleo VMA2.

### Comparación de las entradas de arranque de 26B131

El [ejemplo de inventario](../stela-loader/examples/vma2_inventory.rs)
lee el IPSW local sin extraer archivos a disco. Desde la raíz de Stambha
se ejecuta con el siguiente comando.

```sh
cargo run --locked --offline -p stela-loader --example vma2_inventory -- UniversalMac_27.2.1_26B131_Restore.ipsw
```

Selecciona la variante Customer Erase Install (IPSW) de cada placa.
RestoreBehavior por sí solo resulta ambiguo porque macOS Customer también
declara Erase. El programa comprueba los SHA-384 de DeviceTree, KernelCache
y StaticTrustCache contra el manifiesto incluido y decodifica esos tres
componentes. Esa comprobación de consistencia no autentica el IPSW.
Para OS, SystemVolume, RestoreRamDisk y BaseSystem solo compara las rutas
y los digest declarados, que coinciden entre ambos perfiles en 26B131.

| Observación del cargador | j473ap | vma2macosap |
|---|---:|---:|
| Chip y placa | 0x8112 / 0x24 | 0xfe00 / 0x20 |
| Imagen del núcleo construida en memoria, bytes | 125337600 | 81674240 |
| Segmento ejecutable de entrada | `__TEXT_BOOT_EXEC` | `__TEXT_EXEC` |
| Entradas de StaticTrustCache | 18480 | 18480 |
| Componentes SPTM y TXM de instalación y restauración | Presentes | Ausentes |
| Base de RAM devuelta por board_dram_base | 0x800000000 | Perfil ausente |

El constructor de [boot prepare](../stela-cli/src/boot.rs) pide los dos
monitores y [el arranque instalado](../stela-loader/src/installed.rs)
busca los objetos sptm y trxm. El [diseño del paquete](../stela-loader/src/boot_bundle/layout.rs)
inicia la ejecución en SPTM. VMA2 necesita su propia ruta de preparación
y entrega del control antes de que intervenga el controlador PCI. El
inventario construye imágenes de memoria sin ejecutarlas y mantiene
intactos los requisitos de las placas físicas.

El árbol VMA2 del IPSW deja /memory/reg a cero. La ventana PCI traducida
es [0x50000000, 0x7fff0000). El [modelo de QEMU](https://github.com/qemu/qemu/blob/master/hw/vmapple/vmapple.c)
inicia RAM en 0x70000000 y usa una ventana PCI menor. Combinar esa base
con la ventana original de 26B131 solaparía 268369920 bytes con 8 GiB
de RAM. Es una incompatibilidad entre dos mapas hipotéticamente combinados.
La ruta experimental sitúa la RAM en 0x80000000, al final de arm-io.
Queda por confirmar la base que usaría el firmware de Apple.

## Ensayo de arranque VMA2 en Stambha

El inventario permite generar una imagen de ejecución con un segundo argumento.
Usa una ruta de salida nueva y comprueba los componentes frente al manifiesto
del IPSW. Esa comprobación local no certifica el arranque ante Apple.

```text
cargo run --locked -p stela-loader --example vma2_inventory -- <IPSW> <source.bin>
cargo test --locked -p stela-soc --features vma2-pcie,j473-pcie --lib
```

Compilar stela-boot para x86_64-unknown-uefi con la opción `vma2-boot`.
En un medio de pruebas colocar `source.bin` junto a `EFI/stela/stela.cfg`.
Usar `--system --storage <destino>` y los cuatro parámetros impresos por
`VMA2 raw`. Para la primera prueba se añadió `--budget 30000000` y se
aislaron las escrituras en una capa qcow2 nueva. La opción `vma2-probe`
sigue siendo un ensayo independiente de preparación en memoria.

La imagen de ejecución describe un procesador y 8 GiB. La placa utiliza
el distribuidor y los redistribuidores GICv3, las interfaces ICC de ambos grupos,
PSCI por HVC, salida PL011 y una cola de disco en el segundo dispositivo
PCI. El identificador y la variante del disco raíz siguen el
[modelo VMApple de QEMU](https://github.com/qemu/qemu/blob/master/hw/vmapple/virtio-blk.c).
El modelo de disco admite bloques de 512 o 4096 bytes y exige peticiones
alineadas con el tamaño del bloque físico. El disco auxiliar, la pantalla
virtual y la topología multinúcleo del invitado quedan pendientes.

Para 26B131, la RAM comienza en `0x80000000` y la colección se carga en
`0x81004000`. El desplazamiento respecto del comienzo de un bloque de
32 MiB coincide con el de la dirección virtual de enlace. El código de
arranque construye las primeras tablas con bloques de ese tamaño. Si se
carga directamente en la base de la RAM, el salto a direcciones virtuales
falla. El cargador retira las recetas de propiedades que han quedado sin
resolver antes de calcular la longitud del árbol que leerá XNU.

En la v24 XNU rechazó la caché de confianza por estar tras el kernel.
La v25 situó tanto el árbol como la caché antes del kernel. Falló la
lectura en `0xfffffe0006f8aae0`, cuatro bytes tras el inicio del árbol.
La v26 sitúa solo la caché en `0x80f94000` y el árbol tras la colección.
La [inicialización de memoria de XNU](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/arm64/arm_vm_init.c)
incluye el árbol en EXTRADATA únicamente si SecureDTIsLockedDown() lo indica.
El inventario compara el módulo de la caché con los bytes de la IPSW.

La [cabecera pública de XNU](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/arm64/hv_hvc.h)
da nombre a las llamadas de autenticación de punteros. En esta prueba
`SET_INITIAL_STATE` instala las cinco parejas generadas para este arranque.
La devolución de dos identificadores locales por `GET_DEFAULT_KEYS` en
x2 y x3 es una interpretación experimental del punto de llamada de 26B131.
Falta validar su uso posterior al cambiar de contexto. El motor conserva
las comprobaciones de autenticación. Estas claves son independientes del
SEP, de la identidad de la plataforma y de los servicios de Apple.

La línea `ENTRY` describe la entrada prevista. Comprobar además el contador
de instrucciones y el motivo de parada antes de atribuir progreso al kernel.
Para evaluar ADI hace falta llegar a los servicios de macOS y verificar el
modelo y los eventos del mismo arranque.

### Resultado de la prueba con 26B131

La v26 llegó a PL011 e informó de una instrucción sin implementar en
`0xfffffe000a7f7c54` (`msr ICC_BPR0_EL1, xzr`). La v27 añadió la ruta
FIQ del grupo 0 y separó el reconocimiento y el fin de interrupción de
ambos grupos. Queda pendiente la preempción anidada según BPR.

La v27 imprimió `Darwin Kernel Version 27.2.0` para RELEASE_ARM64_VMAPPLE
y `VM bootstrap done`. Las 516220 páginas libres y 8068 cableadas suman
524288 páginas de 16 KiB (8 GiB). El primer acceso sin dispositivo fue
una lectura en `0x30260000` desde `0xfffffe000a098f88`. El árbol de la
imagen identifica `avp-ctrr` con `reg = (0x20260000, 0x10000)` relativo
a arm-io en `0x10000000`. Tras otra excepción XNU informó de gPanicBase
sin inicializar. La ejecución terminó por el límite de 30 millones de
bloques. Hay que determinar el contrato de protección de memoria y
verificar su aplicación antes de aceptar ese dispositivo como operativo.
No se observó montaje del disco raíz ni ejecución de ADI en esta prueba.

### AVP CTRR y arranque de Golden Gate hasta AppleVirtualPlatform

La v28 instala el dispositivo en `0x30260000`. El modelo experimental
implementa la identificación, la versión y los controles usados por 26B131.
Solo el banco del kernel tiene una región asignada. El firmware la obtiene
de la caché de confianza y la colección, hasta el final de `__TEXT_EXEC`.
Rechaza segmentos modificables dentro del intervalo. Al bloquear el banco
en el desplazamiento `0xb0`, el motor aplica MemoryLocks y la ruta DMA
VirtIO rechaza escrituras solapadas. La prueba de placa verifica que
escribir cero tras el bloqueo no lo revierte.

La v29 agotó 600 millones de bloques en el cálculo de la posición del
indicador de progreso con altura cero. La v30 reservó una superficie de
1024 × 768 × 32 bits en RAM tras BootArgs y llegó a IONVRAM, que detectó
un banco de cero bytes. La v31 entrega un banco CHRP vacío de 64 KiB.
Es una instantánea de arranque sin persistencia y sin variables del huésped
J473. La superficie de arranque aún no se presenta en el visor.

En la v31, con un procesador, 8 GiB y disco temporal, XNU anunció
`CTRR (MMU) Begin: 0x80f94000 End: 0x84867fff, setting lockdown`.
Al detenerse, el motor confirmó `VMA2 avp-ctrr CPU lock=Some((80f94000, 84867fff))`.
La primera lectura sin dispositivo fue en `0x30010000` desde
`0xfffffe0008aa9774` en AppleVirtualPlatform. Según el
[mapa de QEMU](https://github.com/qemu/qemu/blob/master/hw/vmapple/vmapple.c)
y su [interfaz de disco](https://github.com/qemu/qemu/blob/master/hw/vmapple/bdif.c),
corresponde a BDIF, base `0x30000000`, dispositivo AUX `+0x10000`,
registro de estado `+0`. La prueba carecía de un disco auxiliar BDIF.
El kernel entró en pánico antes de llegar al App Store. No hay un resultado
de ADI para esta configuración.

### BDIF auxiliar en 26B131

Con la VM apagada, `python crates/stela-soc/vma2_aux.py system.raw prueba.qcow2 --img qemu-img`
crea una capa nueva sobre el disco Stambha de una partición. Añade 65536
sectores de 512 bytes en el espacio ampliado. Pasar la opción
`--vma2-aux STELAANS:<GUID>` impresa por el programa a stela.cfg y usar la
capa como disco de QEMU. El firmware sin esa opción conserva el mapa previo.
El disco principal sigue en VirtIO. BDIF solo atiende AUX en 0x30010000.

La capa conserva las escrituras mientras la base no cambie. Antes de
volver a usar el disco original por separado, exportar AUX con la VM
apagada. Usar el primer sector impreso multiplicado por 512 como OFFSET.

```
qemu-img convert --image-opts -O raw "driver=raw,offset=OFFSET,size=33554432,file.driver=qcow2,file.file.driver=file,file.file.filename=prueba.qcow2" bdif.raw
```

Para otra prueba sobre la base actualizada, crear una capa nueva con
`--aux bdif.raw` y actualizar el GUID en stela.cfg. No reutilizar capas
antiguas con una base modificada. La copia inicial está vacía y no
contiene un sistema de archivos ni material de aprovisionamiento.

La v33 confirmó el bloqueo CTRR, una consulta de registros BDIF y cero
transferencias BDIF. AppleCredentialManager comunicó AVP=YES y USESEP=NO.
AppleVirtualPlatform provocó una excepción en 0xfffffe0008ab58a8 al
escribir en 0x4ffff8, fuera de la ventana AUX. No se llegó a ADI.
La persistencia se comprobó aparte mediante escritura, cierre y reapertura
de un archivo desde el controlador y mediante importación y exportación
de 32 MiB sintéticos en una capa qcow2 desechable.

### Configuración DMA de AppleVirtualPlatform en 26B131

En la colección local, la escritura en `0x4ffff8` corresponde a
`AppleVirtualPlatformDma::performDmaNoAlloc`. La llamada desde
`AppleVirtualPlatformARMPE::readDMAConfigRegister` entrega por MMIO
una dirección física de 64 bits. El modelo experimental lee un descriptor
de 24 bytes en orden little-endian. Los campos son versión (u16), dirección
de transferencia (u8), finalización (u8), selector (u32), dirección del
búfer (u64) y capacidad (u64). Al responder, sustituye los dos últimos
campos por estado y longitud y escribe la finalización en último lugar.
Las escrituras pasan por la misma protección CTRR que BDIF y VirtIO.

La v34 registró una lectura de versión 1, selector 1, con 4096 bytes de
capacidad. El constructor de la placa puede aportar el dato mediante
`set_vma2_config_one`. Se desconoce el contenido que espera el invitado.
Sin dato configurado, la respuesta experimental fue ENOENT (2), con cero
fallos de descriptor. XNU continuó hasta una lectura en `0x4006cc`.

La v35 expone allí 32 bytes de solo lectura para
`AppleVirtualPlatformHostInfo::hostHardwarePlatform`. Con el mismo EFI
y una parada de diagnóstico en `0xfffffe0008ab832c` (v36), el contador
de lecturas fue 8 y el búfer invitado contenía `Stambha-x86_64`.
Sin esa parada, la v35 terminó en AppleS8000AES al leer `0x30230000`
desde `0xfffffe00086ff3fc`. El controlador anunció dos regiones de
0x4000 bytes en `0x30220000` y `0x30230000`. No hubo prueba de ADI.

### AppleS8000AES en VMA2, 26B131

La v37 reutiliza el motor AES existente con dos regiones de 16 KiB en
`0x30220000` y `0x30230000`. El árbol de Golden Gate contiene
`aes,s8000`, versión 3, y la pareja de interrupción (50, 1) del GIC.
El modelo usa 36 bits para las direcciones. El DMA físico pasa por la
protección CTRR y el GIC recibe el nivel de la línea 50 incluso al
reconocer una interrupción sin añadir comandos a la cola. Las claves
de hardware permanecen deshabilitadas. La prueba
`vma2_aes_software_key_dma_ctrr_and_gic` verifica un bloque AES-128
con clave de software, la interrupción de fin de comando, su retirada
y el rechazo de una escritura en la zona del kernel.

En tres arranques con el mismo EFI, AppleS8000AES anunció ambas regiones,
versión 3 y ancho 36. No se repitió el fallo en `0x30230000`. La v37
se detuvo en AppleParavirtIOSurface al leer `0x30211028`. Dos arranques
con un punto de parada en el retorno de AppleS8000AESAccelerator::start
(`0xfffffe00086fcbb8`, medio v38) fallaron antes de alcanzarlo, uno al
escribir en `0x20050010` (PL031) y otro al leer `0x30240018` (avp-rtc).
El orden de inicio varía. No quedaron confirmados el retorno del
controlador, una transferencia AES iniciada por macOS ni el resultado de ADI.

### VMA2, relojes e inicio de IOSurface (26B131, v39 y v40)

PL031 y AVP RTC usan el mismo instante UTC del firmware y el contador de
24 MHz. La carga de PL031 afecta solo a ese reloj. Se modelan su alarma
y la línea 34 del GIC. AVP entrega microsegundos y conserva el control y
la máscara. No genera eventos de suspensión ni de ajuste del anfitrión.
Sigue apareciendo `Failed to read AvpRtc NVRAM variable` en algunos arranques.

El mapper de IOSurface en `0x30210000` anuncia el formato básico y acepta
la configuración inicial de la tabla y la cola. Aún falta el servicio
gráfico que conecta las superficies con el anfitrión. Las solicitudes
de trabajo se rechazan sin avanzar el índice de finalización.

En tres arranques v39, el primer acceso sin dispositivo fue la escritura
de 0x40 en `0x2006040c`. La v40 incorpora PL061 con botones en reposo.
Sobre la misma capa temporal con 8 GiB de RAM invitada se observó lo siguiente.

| Arranque v40 | PL031 | AVP RTC | IOSurface | Primera parada |
|---|---:|---:|---:|---|
| 1 | 0 | 0 | 6 | AppleParavirtGPUIOGPUFamily lee `0x30201018` en `0xfffffe00086b1750` |
| 2 | 3 | 5 | 0 | AppleVirtualPlatformPCIEMSIController.cpp, línea 64 |
| 3 | 3 | 0 | 0 | Misma aserción MSI en `0xfffffe0008ab8738` |

Las cifras cuentan accesos MMIO. El orden de inicio varía y no se
confirmó la inicialización de los tres en una misma ejecución. Revisar
el registro de tipo del marco MSI (`type & kTypeRegisterValidMask`) y
el dispositivo APV_GFX. Ningún arranque llegó a ADIProvisioningEnd.
La comparación de AUX con la copia previa dio contenido idéntico.

### VMA2, MSI, detección gráfica y disco raíz (26B131, v41 a v45)

El marco MSI publica el bit válido, SPI inicial 96 y 32 vectores. La prueba
local comprueba ambos extremos, reconocimiento y fin de interrupción.
APV_GFX permite el sondeo de 32 bits y la desactivación del controlador.
La versión cero indica que no hay procesador de comandos PVG disponible.
Faltan renderizado, mapeo de superficies en el anfitrión e interrupciones
gráficas. El transporte VirtIO del disco sigue usando INTx.

La v41 llegó a esperar un medio Apple_HFS. Para reproducir la v42 se
añadió `rd=uuid boot-uuid=<grupo del volumen instalado>` a los argumentos
de la copia temporal. Desde la v43 también se rellenó en la copia la
propiedad vacía `/chosen/apfs-preboot-uuid` con el mismo UUID y un NUL
(37 bytes). El EFI no contiene identificadores específicos de la VM.
En v42 hubo un rechazo DMA. Con v43 y v44 el disco completó nueve
lecturas, sin que se publicara el volumen raíz.

La v45 anuncia VIRTIO_BLK_F_BLK_SIZE y verifica las cabeceras GPT de
4 KiB dentro de la partición de 512 bytes. La capacidad termina en la
cabecera secundaria y las solicitudes siguen contando sectores de 512.
En dos arranques independientes con la misma capa temporal se registraron
745 servicios y 745 finalizaciones, una lectura del tipo MSI, cero mensajes
MSI y la secuencia de GPU de dos lecturas, propuesta y consulta de versión.
AppleFileSystemDriver publicó Macintosh HD como disk3s1 en ambos.

APFS no encontró el hash raíz y el manifiesto reenviados por el cargador
ni `root-snapshot-name`. Ambos arranques terminaron en
`apfs_vfsops.c:2921` al seleccionar la instantánea, antes de ADI.
Revisar la entrega de los metadatos auténticos de Preboot por la ruta
VMA2 en comparación con `stela-loader/src/boot_bundle.rs`. El fallo no
demuestra que el volumen original tenga el sello dañado.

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
