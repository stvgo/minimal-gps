> **Idioma / Language:** Español · [English](README.en.md)

# Minimal GPS

![Minimal GPS Navegador Circular para Moto](assets/brand/minimal-gps-cover.png)

**Navegador GPS compacto y minimalista para motocicleta**, pensado para las vías, ciudades y carreteras de **Colombia y Latinoamérica**.

Una pantalla circular AMOLED montada en el manubrio y tu celular (Android o iPhone) guardado en el bolsillo o en la chaqueta. El teléfono se encarga del GPS, la búsqueda de destinos y el cálculo de rutas; la pantalla circular muestra por Bluetooth (BLE) las indicaciones paso a paso, el mapa de entorno, la velocidad, el rumbo y controles rápidos.

Proyecto mantenido por **Stiven Valeriano** ([@stvgo](https://github.com/stvgo)), basado en la placa **Waveshare ESP32-S3-Touch-AMOLED-1.75C** y adaptado con infraestructura de mapas y rutas pensada para nuestra región (Google Maps Places/Routes, OpenStreetMap, Protomaps PMTiles y Nominatim).

---

## ¿Qué incluye este repositorio?

| Componente | Descripción | Ubicación |
| --- | --- | --- |
| **Firmware ESP32-S3** | Interfaz circular 466×466 (LVGL + BaRing UI), mapa vectorial en tiempo real, velocímetro, brújula/IMU y control multimedia por BLE | [platforms/esp32](platforms/esp32/README.md) |
| **Backend Rust (`backend-rs`)** | Gateway de alto rendimiento listo para Railway/Docker: Google Maps Places & Routes, tiles z15 vía Protomaps PMTiles / OSM Overpass, búsqueda Nominatim y asesoría con Gemini | [backend-rs](backend-rs) · [Dockerfile](Dockerfile) |
| **App Android** | Aplicación nativa en Kotlin + Jetpack Compose con núcleo de navegación compartido en C++ y comunicación BLE | [platforms/android](platforms/android/README.md) |
| **App iOS** | Aplicación nativa en Swift con núcleo compartido en C++, soporte para mapas offline/online y control de Apple Music | [platforms/ios](platforms/ios/README.md) |
| **Núcleo compartido (`shared`)** | Lógica de navegación en C++, protocolo BLE v1, UI compartida y soporte de mapas | [shared](shared) |
| **Hardware y Carcasa** | Diseños de referencia, esquemáticos, PCB y carcasa V3 (archivos históricos del proyecto base) | [hardware](hardware/README.md) |

---

## Características principales para rodar en Colombia / LATAM

- **Rutas y lugares reales en la región:** Integración en `backend-rs` con **Google Maps Places & Routes** para búsquedas precisas de direcciones, barrios, municipios y puntos de interés en Colombia y Latinoamérica.
- **Mapas de entorno (z15) sin depender de servicios chinos:** Carga de vías y edificios mediante **Protomaps PMTiles**, **OSM Overpass** (con *circuit breaker* y caché en bytes) y búsqueda de ciudades con **Nominatim**.
- **Pantalla circular 466×466 de alto contraste:**
  - **Flecha fija** apuntando al frente + **línea blanca** con la ruta activa.
  - **Vías y edificaciones en gris** para entender glorietas, cruces complejos y desvíos de un vistazo.
  - **Indicador de maniobra** (recto, giro, retorno/glorieta) y distancia dinámica en `m` / `km`.
  - **Velocímetro y rumbo** con apoyo del sensor IMU integrado (QMI8658) para suavizar giros.
- **Estabilidad en ruta:** Anclaje de origen y filtro de deriva GNSS para evitar recálculos falsos cuando estás detenido en un semáforo o trancón.
- **Despliegue sencillo del backend:** Listo para subir a **Railway** con [railway.json](railway.json) y [Dockerfile](Dockerfile) (puerto `8080`, healthcheck en `/healthz`).

---

## Inicio rápido

### 1. Backend (`backend-rs`)
El backend en Rust centraliza las consultas de rutas, geocodificación y tiles para no exponer llaves en las apps móviles.
- Configura tus variables de entorno (por ejemplo, API key de Google Maps / Gemini según tu despliegue).
- Puedes correrlo localmente con Cargo o desplegarlo directamente en Railway usando el [Dockerfile](Dockerfile).

### 2. Firmware ESP32-S3 (Waveshare 1.75C)
- Requiere **ESP-IDF** configurado para ESP32-S3.
- Consulta las instrucciones de compilación y flasheo en [platforms/esp32/README.md](platforms/esp32/README.md).

### 3. App Móvil (Android / iOS)
- **Android:** Abre [platforms/android](platforms/android) en Android Studio o compila con Gradle (`./gradlew assembleDebug`).
- **iOS:** Abre el proyecto en [platforms/ios](platforms/ios) con Xcode.

---

## Documentación adicional

La documentación técnica detallada del hardware original y guías heredadas se encuentra en [docs/](docs/PROJECT_DOCUMENTATION.md) (principalmente en inglés y chino del proyecto base):

- [Guía DIY Waveshare (EN)](docs/WAVESHARE_DIY_GUIDE.en.md)
- [Manual de usuario (EN)](docs/USER_MANUAL.en.md)
- [Arquitectura del sistema (EN)](docs/ARCHITECTURE.en.md)
- [Protocolo BLE v1 (EN)](shared/protocol/ble-navigation-v1.en.md)

---

## Licencia y atribución

Este repositorio es un fork adaptado y mantenido por **Stiven Valeriano** ([@stvgo](https://github.com/stvgo)) a partir del proyecto original `moto-gps-waveshare` (ahora renombrado a **Minimal GPS**).
Consulta [LICENSE.md](LICENSE.md), [NOTICE](NOTICE) y [THIRD_PARTY_NOTICES.en.md](THIRD_PARTY_NOTICES.en.md) para más detalles sobre licencias y componentes de terceros.
