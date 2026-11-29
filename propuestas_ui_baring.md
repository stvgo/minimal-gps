# Propuestas de Interfaz · Estilo BariWeekend (BaRing)

Todas las vistas están diseñadas a escala real para la pantalla circular **466×466 AMOLED** usando únicamente primitivas y fuentes soportadas nativamente por LVGL 9 en el ESP32-S3 (sin caracteres faltantes).

---

## 1. Opciones para la pantalla principal de Navegación

### Opción A — Minimapa estilo BaRing + Telemetría *(Recomendada)*
![Opción A — Minimapa estilo BaRing + Telemetría](docs/ui-preview/nav_opcion_a_baring.png)

* **Estilo visual:** Ruta activa en **ámbar/naranja de alto contraste** sobre calles tenues y edificios oscuros, con cono frontal tipo faro delante del marcador.
* **Telemetría en conducción:** Giro + distancia + **velocidad (`km/h`) + distancia restante y ETA** en la misma vista.
* **Borde circular:** Aro exterior de progreso que cambia a **rojo** al recalcular/exceder límite y **verde** al llegar.

---

### Opción B — Minimapa actual + Borde de estado
![Opción B — Minimapa actual + Borde de estado](docs/ui-preview/nav_opcion_b_actual.png)

* **Estilo visual:** Conserva el minimapa actual con ruta blanca y límite de velocidad a la derecha.
* **Mejora:** Añade borde circular exterior de estado y textos unificados en español.

---

### Opción C — Minimalista Cockpit sin mapa
![Opción C — Minimalista Cockpit sin mapa](docs/ui-preview/nav_opcion_c_cockpit.png)

* **Estilo visual:** Fondo negro puro OLED sin mapa de calles ni edificios (máxima legibilidad de un vistazo).
* **Contenido:** Flecha de giro grande y distancia centradas, velocidad y ETA abajo, y aro exterior grueso de progreso/estado.

---

### Comparativa rápida

| Aspecto | Opción A · BaRing + Minimapa (Rec.) | Opción B · Actual + Borde | Opción C · Cockpit sin mapa |
| :--- | :--- | :--- | :--- |
| **Mapa de calles** | Sí (calles/edificios tenues + cono frontal) | Sí (estilo actual) | No (fondo negro puro OLED) |
| **Color de ruta** | Ámbar / Naranja de alto contraste | Blanco con sombra gris | Aro circular naranja de progreso |
| **Datos visibles** | Giro + distancia + **velocidad + distancia/ETA** | Giro + distancia + límite de velocidad | Giro gigante + distancia + **velocidad + distancia/ETA** |
| **Borde circular** | Aro de progreso + alerta roja (desvío/límite) o verde (llegada) | Aro fino de estado + barra inferior | Aro grueso de progreso y estado |

---

## 2. Pantallas secundarias confirmadas (3 páginas totales)

Se eliminan **Música** y **Brújula**. Al hacer swipe lateral o pulsar **BOOT**, el ciclo queda en:
`Navegación` → `Velocímetro` → `Dispositivo / Sistema`.

![Velocímetro y apartado Dispositivo / Sistema rediseñado](docs/ui-preview/pages_secundarias_preview.png)

### Mejoras clave incluidas en Dispositivo / Sistema
* **Estética circular AMOLED:** Tarjetas oscuras centradas en el área segura del círculo, con arco exterior de nivel de batería y píldora superior de estado BLE.
* **Controles reales:** Sustituye el volumen simulado por **Brillo (`-` / `+` con barra de 4 niveles)**, botón **DEMO ON/OFF** para probar ruta simulada sin teléfono, y botón **APAGAR** directo al AXP2101.
* **Correcciones:** Textos 100% en español compatibles con Montserrat (eliminando el `·` que generaba cuadros `□` y el fallo que impedía mostrar `0%`).
