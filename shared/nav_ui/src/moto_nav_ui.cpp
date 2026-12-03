#include "moto_nav_ui.h"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <type_traits>

#include "lvgl.h"

LV_FONT_DECLARE(moto_font_nav_16);

namespace {

constexpr lv_color_t kBlack = LV_COLOR_MAKE(0x05, 0x06, 0x07);
constexpr lv_color_t kWhite = LV_COLOR_MAKE(0xF3, 0xF4, 0xEF);
constexpr lv_color_t kIce = LV_COLOR_MAKE(0xB8, 0xED, 0xF5);
constexpr lv_color_t kGraphite = LV_COLOR_MAKE(0x30, 0x35, 0x39);
// Real surrounding roads need to remain legible on the AMOLED's true-black
// background.  LV_OPA_70 is 70/255 (not 70 percent), which made the previous
// road layer effectively disappear on the physical display.
constexpr lv_color_t kRoadGray = LV_COLOR_MAKE(0x42, 0x47, 0x4B);
constexpr lv_color_t kRoadMajor = LV_COLOR_MAKE(0x62, 0x69, 0x6D);
constexpr lv_color_t kRoadMinor = LV_COLOR_MAKE(0x2B, 0x30, 0x33);
constexpr lv_color_t kBuildingGray = LV_COLOR_MAKE(0x24, 0x29, 0x2C);
constexpr lv_color_t kBuildingLandmark = LV_COLOR_MAKE(0x38, 0x40, 0x44);
constexpr lv_color_t kQuiet = LV_COLOR_MAKE(0x78, 0x7E, 0x7F);
constexpr lv_color_t kSoft = LV_COLOR_MAKE(0xAE, 0xB2, 0xB0);
constexpr lv_color_t kAmber = LV_COLOR_MAKE(0xE6, 0xC8, 0x4F);
constexpr lv_color_t kBaringOrange = LV_COLOR_MAKE(0xFF, 0x91, 0x24);
constexpr lv_color_t kRed = LV_COLOR_MAKE(0xFF, 0x4B, 0x43);
constexpr lv_color_t kGreen = LV_COLOR_MAKE(0x69, 0xD4, 0x94);
constexpr lv_color_t kDarkCard = LV_COLOR_MAKE(0x14, 0x17, 0x1B);
constexpr lv_color_t kDarkRedCard = LV_COLOR_MAKE(0x2C, 0x12, 0x12);
constexpr lv_color_t kDarkGreenCard = LV_COLOR_MAKE(0x12, 0x26, 0x1A);
constexpr double kPi = 3.14159265358979323846;
constexpr int kSpeedTickCount = 18;
constexpr int kDesignWidth = 360;
constexpr std::uint32_t kPageDotsVisibleMs = 5'000;
// Keep LVGL, the UI interpolation timer and IMU presentation on the same
// 40 Hz cadence. The previous 40/33 ms mismatch periodically produced a
// 66 ms visual gap even when both tasks were otherwise keeping up.
constexpr std::uint32_t kRouteMotionFrameMs = 25;
static_assert(LV_DEF_REFR_PERIOD == kRouteMotionFrameMs,
              "LVGL refresh and map motion must use the same cadence");
constexpr std::uint32_t kConnectionSuccessHoldMs = 920;
constexpr std::uint32_t kPowerConfirmTimeoutMs = 3'000;

enum class LifecycleVisual : std::uint8_t {
    Hidden = 0,
    PhoneOffline,
    PhoneConnecting,
    Connected,
    Ready,
    Planning,
};

constexpr int px(int value) {
    return value >= 0
               ? (value * MOTO_UI_CANVAS_WIDTH + kDesignWidth / 2) /
                     kDesignWidth
               : -((-value * MOTO_UI_CANVAS_WIDTH + kDesignWidth / 2) /
                   kDesignWidth);
}

constexpr double px(double value) {
    return value * static_cast<double>(MOTO_UI_CANVAS_WIDTH) /
           static_cast<double>(kDesignWidth);
}

struct MapPolyline {
    const lv_point_precise_t *points = nullptr;
    std::uint16_t count = 0;
};

struct Ui {
    lv_obj_t *screen = nullptr;
    lv_obj_t *pages[MOTO_UI_PAGE_COUNT]{};
    lv_obj_t *page_dots[MOTO_UI_PAGE_COUNT]{};
    lv_timer_t *page_dots_timer = nullptr;
    moto_ui_page_t page = MOTO_UI_PAGE_NAVIGATION;
    bool page_dots_visible = true;

    lv_obj_t *nav_map = nullptr;
    lv_obj_t *nav_buildings[MOTO_UI_BUILDING_FOOTPRINT_CAPACITY]{};
    MapPolyline nav_building_lines[MOTO_UI_BUILDING_FOOTPRINT_CAPACITY]{};
    lv_point_precise_t nav_building_points[
        MOTO_UI_BUILDING_POINT_CAPACITY +
        MOTO_UI_BUILDING_FOOTPRINT_CAPACITY]{};
    float nav_building_x[MOTO_UI_BUILDING_POINT_CAPACITY]{};
    float nav_building_y[MOTO_UI_BUILDING_POINT_CAPACITY]{};
    float nav_building_target_x[MOTO_UI_BUILDING_POINT_CAPACITY]{};
    float nav_building_target_y[MOTO_UI_BUILDING_POINT_CAPACITY]{};
    moto_ui_building_span_t
        nav_building_spans[MOTO_UI_BUILDING_FOOTPRINT_CAPACITY]{};
    std::uint8_t nav_building_point_count = 0;
    std::uint8_t nav_building_footprint_count = 0;
    std::uint32_t nav_building_scene_revision = 0;
    lv_obj_t *nav_roads[MOTO_UI_ROAD_POLYLINE_CAPACITY]{};
    MapPolyline nav_road_lines[MOTO_UI_ROAD_POLYLINE_CAPACITY]{};
    lv_point_precise_t nav_road_points[MOTO_UI_ROAD_POINT_CAPACITY]{};
    float nav_road_x[MOTO_UI_ROAD_POINT_CAPACITY]{};
    float nav_road_y[MOTO_UI_ROAD_POINT_CAPACITY]{};
    float nav_road_target_x[MOTO_UI_ROAD_POINT_CAPACITY]{};
    float nav_road_target_y[MOTO_UI_ROAD_POINT_CAPACITY]{};
    moto_ui_polyline_span_t
        nav_road_spans[MOTO_UI_ROAD_POLYLINE_CAPACITY]{};
    std::uint8_t nav_road_point_count = 0;
    std::uint8_t nav_road_polyline_count = 0;
    std::uint32_t nav_road_scene_revision = 0;
    lv_obj_t *nav_route_shadow = nullptr;
    lv_obj_t *nav_route = nullptr;
    MapPolyline nav_route_shadow_line{};
    MapPolyline nav_route_line{};
    lv_point_precise_t nav_route_points[MOTO_UI_ROUTE_POINT_CAPACITY]{};
    float nav_route_x[MOTO_UI_ROUTE_POINT_CAPACITY]{};
    float nav_route_y[MOTO_UI_ROUTE_POINT_CAPACITY]{};
    float nav_route_target_x[MOTO_UI_ROUTE_POINT_CAPACITY]{};
    float nav_route_target_y[MOTO_UI_ROUTE_POINT_CAPACITY]{};
    std::uint8_t nav_route_point_count = 0;
    std::uint8_t nav_route_target_count = 0;
    std::uint32_t nav_route_identity = 0;
    std::uint32_t nav_route_generation = 0;
    lv_timer_t *nav_route_motion_timer = nullptr;
    lv_obj_t *nav_marker = nullptr;
    lv_obj_t *nav_status = nullptr;
    lv_obj_t *nav_distance = nullptr;
    lv_obj_t *nav_unit = nullptr;
    lv_obj_t *nav_maneuver = nullptr;
    moto_maneuver_t nav_maneuver_type = MOTO_MANEUVER_STRAIGHT;
    lv_obj_t *nav_limit = nullptr;
    lv_obj_t *nav_limit_value = nullptr;
    lv_obj_t *nav_speed_value = nullptr;
    lv_obj_t *nav_speed_unit = nullptr;
    lv_obj_t *nav_trip_info = nullptr;
    lv_obj_t *nav_progress = nullptr;

    // A full-screen empty-state surface replaces the old tiny
    // WAITING FOR PHONE / WAITING FOR ROUTE caption. It is kept inside the
    // navigation page so the speed and system tools remain independently
    // usable while the phone is disconnected.
    lv_obj_t *nav_lifecycle = nullptr;
    lv_obj_t *nav_lifecycle_symbol = nullptr;
    lv_obj_t *nav_lifecycle_title = nullptr;
    lv_obj_t *nav_lifecycle_subtitle = nullptr;
    lv_obj_t *nav_lifecycle_kicker = nullptr;
    lv_timer_t *nav_lifecycle_timer = nullptr;
    lv_timer_t *nav_success_timer = nullptr;
    moto_ui_phone_connection_t phone_connection = MOTO_UI_PHONE_OFFLINE;
    LifecycleVisual lifecycle_visual = LifecycleVisual::Hidden;
    LifecycleVisual lifecycle_target = LifecycleVisual::Hidden;
    std::uint16_t lifecycle_phase_deg = 0;
    bool lifecycle_success_active = false;
    bool navigation_has_guidance = false;
    bool navigation_route_request_in_flight = false;

    lv_obj_t *speed_arc = nullptr;
    lv_obj_t *speed_value = nullptr;
    lv_obj_t *speed_trip_pill = nullptr;
    lv_obj_t *speed_trip_label = nullptr;
    lv_obj_t *speed_ticks[kSpeedTickCount]{};
    lv_point_precise_t speed_tick_points[kSpeedTickCount][2]{};

    moto_page_change_callback_t page_callback = nullptr;
    void *page_callback_context = nullptr;
    moto_demo_change_callback_t demo_callback = nullptr;
    void *demo_callback_context = nullptr;
    moto_device_command_callback_t device_callback = nullptr;
    void *device_callback_context = nullptr;

    lv_obj_t *device_bat_arc = nullptr;
    lv_obj_t *device_title = nullptr;
    lv_obj_t *device_ble_pill = nullptr;
    lv_obj_t *device_ble_dot = nullptr;
    lv_obj_t *device_ble_val = nullptr;
    lv_obj_t *device_battery_val = nullptr;
    lv_obj_t *device_battery_sub = nullptr;
    lv_obj_t *device_battery_volt = nullptr;
    lv_obj_t *device_bright_val = nullptr;
    lv_obj_t *device_bright_bars[4]{};
    lv_obj_t *device_bright_minus_btn = nullptr;
    lv_obj_t *device_bright_plus_btn = nullptr;
    lv_obj_t *device_demo_btn = nullptr;
    lv_obj_t *device_demo_lbl = nullptr;
    lv_obj_t *device_power_btn = nullptr;
    lv_obj_t *device_power_lbl = nullptr;
    lv_timer_t *device_power_confirm_timer = nullptr;
    bool device_power_confirm_armed = false;
    lv_obj_t *device_diag_val = nullptr;
    moto_device_state_t device{};

    bool demo_active = false;
    bool reduce_motion = false;
} ui;

void reset_ui_state() {
    static_assert(std::is_trivially_copyable_v<Ui>,
                  "Ui must remain safe to reset without a stack temporary");

    // `ui = {}` materializes the complete aggregate as a temporary.  The
    // offline map buffers make Ui about 15 KiB, so that temporary can consume
    // nearly the whole ESP-IDF main-task stack before LVGL is called.  Clear
    // the retained instance in place and restore the non-zero defaults.
    std::memset(static_cast<void *>(&ui), 0, sizeof(ui));
    ui.page = MOTO_UI_PAGE_NAVIGATION;
    ui.page_dots_visible = true;
    ui.nav_maneuver_type = MOTO_MANEUVER_STRAIGHT;
    ui.phone_connection = MOTO_UI_PHONE_OFFLINE;
    ui.lifecycle_visual = LifecycleVisual::Hidden;
    ui.lifecycle_target = LifecycleVisual::Hidden;
    // Force the first geometry payload to bind every mutable LVGL line even
    // when its protocol revision happens to start at zero.
    ui.nav_route_generation = ~std::uint32_t{0};
    ui.nav_route_identity = ~std::uint32_t{0};
    ui.nav_road_scene_revision = ~std::uint32_t{0};
    ui.nav_building_scene_revision = ~std::uint32_t{0};
}

lv_obj_t *make_layer(lv_obj_t *parent) {
    lv_obj_t *layer = lv_obj_create(parent);
    lv_obj_remove_style_all(layer);
    lv_obj_set_size(layer, MOTO_UI_CANVAS_WIDTH, MOTO_UI_CANVAS_HEIGHT);
    lv_obj_set_pos(layer, 0, 0);
    lv_obj_remove_flag(layer, LV_OBJ_FLAG_SCROLLABLE);
    return layer;
}

lv_obj_t *make_label(lv_obj_t *parent, const lv_font_t *font,
                     lv_color_t color, const char *text) {
    lv_obj_t *label = lv_label_create(parent);
    lv_obj_set_style_text_font(label, font, 0);
    lv_obj_set_style_text_color(label, color, 0);
    lv_label_set_text(label, text);
    return label;
}

lv_color_t traffic_color(moto_traffic_t traffic) {
    switch(traffic) {
        case MOTO_TRAFFIC_CLEAR: return kIce;
        case MOTO_TRAFFIC_SLOW: return kAmber;
        case MOTO_TRAFFIC_CONGESTED:
        case MOTO_TRAFFIC_SEVERE: return kRed;
        default: return kQuiet;
    }
}

void update_device_view();
void disarm_power_confirm();

void draw_vehicle_marker(lv_event_t *event) {
    lv_obj_t *object = lv_event_get_target_obj(event);
    lv_area_t area;
    lv_obj_get_coords(object, &area);
    lv_layer_t *layer = lv_event_get_layer(event);

    lv_draw_triangle_dsc_t triangle;
    lv_draw_triangle_dsc_init(&triangle);
    triangle.color = kBlack;
    triangle.opa = LV_OPA_COVER;
    triangle.p[0] = {static_cast<lv_value_precise_t>(area.x1 + px(17)),
                     static_cast<lv_value_precise_t>(area.y1)};
    triangle.p[1] = {static_cast<lv_value_precise_t>(area.x1),
                     static_cast<lv_value_precise_t>(area.y1 + px(36))};
    triangle.p[2] = {static_cast<lv_value_precise_t>(area.x1 + px(34)),
                     static_cast<lv_value_precise_t>(area.y1 + px(36))};
    lv_draw_triangle(layer, &triangle);

    triangle.color = kWhite;
    triangle.p[0] = {static_cast<lv_value_precise_t>(area.x1 + px(17)),
                     static_cast<lv_value_precise_t>(area.y1 + px(5))};
    triangle.p[1] = {static_cast<lv_value_precise_t>(area.x1 + px(6)),
                     static_cast<lv_value_precise_t>(area.y1 + px(30))};
    triangle.p[2] = {static_cast<lv_value_precise_t>(area.x1 + px(28)),
                     static_cast<lv_value_precise_t>(area.y1 + px(30))};
    lv_draw_triangle(layer, &triangle);
}

void update_page_dots() {
    for(int i = 0; i < MOTO_UI_PAGE_COUNT; ++i) {
        const bool active = i == static_cast<int>(ui.page);
        lv_obj_set_size(ui.page_dots[i], px(active ? 16 : 5), px(5));
        lv_obj_set_style_radius(ui.page_dots[i], px(3), 0);
        lv_obj_set_style_bg_color(ui.page_dots[i], active ? kWhite : kGraphite, 0);
        lv_obj_set_x(ui.page_dots[i], px(157 + i * 19 - (active ? 5 : 0)));
        if(ui.page_dots_visible) {
            lv_obj_remove_flag(ui.page_dots[i], LV_OBJ_FLAG_HIDDEN);
        } else {
            lv_obj_add_flag(ui.page_dots[i], LV_OBJ_FLAG_HIDDEN);
        }
    }
}

void hide_page_dots(lv_timer_t *) {
    ui.page_dots_visible = false;
    update_page_dots();
    if(ui.page_dots_timer != nullptr) lv_timer_pause(ui.page_dots_timer);
}

void reveal_page_dots() {
    if(ui.screen == nullptr || ui.page_dots[0] == nullptr) return;
    ui.page_dots_visible = true;
    update_page_dots();
    if(ui.page_dots_timer != nullptr) {
        lv_timer_set_period(ui.page_dots_timer, kPageDotsVisibleMs);
        lv_timer_reset(ui.page_dots_timer);
        lv_timer_resume(ui.page_dots_timer);
    }
}

void interaction_event(lv_event_t *) {
    reveal_page_dots();
}

void install_interaction_wake(lv_obj_t *object) {
    if(object == nullptr) return;
    lv_obj_add_event_cb(object, interaction_event, LV_EVENT_PRESSED, nullptr);
    const std::uint32_t child_count = lv_obj_get_child_count(object);
    for(std::uint32_t index = 0; index < child_count; ++index) {
        install_interaction_wake(lv_obj_get_child(object,
                                                  static_cast<int32_t>(index)));
    }
}

void show_page(moto_ui_page_t page, bool reveal_on_same_page = false) {
    if(page < MOTO_UI_PAGE_NAVIGATION || page >= MOTO_UI_PAGE_COUNT) return;
    const bool changed = page != ui.page;
    if(changed && ui.page == MOTO_UI_PAGE_DEVICE) {
        disarm_power_confirm();
    }
    ui.page = page;
    for(int i = 0; i < MOTO_UI_PAGE_COUNT; ++i) {
        if(i == static_cast<int>(page)) {
            lv_obj_remove_flag(ui.pages[i], LV_OBJ_FLAG_HIDDEN);
        } else {
            lv_obj_add_flag(ui.pages[i], LV_OBJ_FLAG_HIDDEN);
        }
    }
    if(page == MOTO_UI_PAGE_DEVICE) {
        update_device_view();
    }
    update_page_dots();
    // Navigation state arrives continuously. Only a real page transition or
    // user action may restart the five-second affordance timer.
    if(changed || reveal_on_same_page) reveal_page_dots();
}

void gesture_event(lv_event_t *) {
    lv_indev_t *indev = lv_indev_active();
    if(indev == nullptr) return;
    const lv_dir_t direction = lv_indev_get_gesture_dir(indev);
    int next = static_cast<int>(ui.page);
    if(direction == LV_DIR_LEFT) {
        next = (next + 1) % MOTO_UI_PAGE_COUNT;
    } else if(direction == LV_DIR_RIGHT) {
        next = (next + MOTO_UI_PAGE_COUNT - 1) % MOTO_UI_PAGE_COUNT;
    } else {
        return;
    }
    const auto requested = static_cast<moto_ui_page_t>(next);
    show_page(requested, true);
    if(ui.page_callback != nullptr) {
        ui.page_callback(requested, ui.page_callback_context);
    }
    reveal_page_dots();
    lv_indev_wait_release(indev);
}

void draw_map_line(lv_layer_t *layer, const lv_draw_line_dsc_t &line) {
    const lv_area_t original_clip = layer->_clip_area;
    lv_area_t visible{
        std::max(original_clip.x1, static_cast<int32_t>(
            std::min(line.p1.x, line.p2.x) - line.width)),
        std::max(original_clip.y1, static_cast<int32_t>(
            std::min(line.p1.y, line.p2.y) - line.width)),
        std::min(original_clip.x2, static_cast<int32_t>(
            std::max(line.p1.x, line.p2.x) + line.width)),
        std::min(original_clip.y2, static_cast<int32_t>(
            std::max(line.p1.y, line.p2.y) + line.width)),
    };
    if(visible.x1 > visible.x2 || visible.y1 > visible.y2) return;
    const float dx = static_cast<float>(line.p2.x - line.p1.x);
    const float dy = static_cast<float>(line.p2.y - line.p1.y);
    constexpr int32_t band_height = 32;
    if(std::abs(dy) <= band_height || std::abs(dx) <= 64.0F ||
       visible.y2 - visible.y1 < band_height) {
        lv_draw_line(layer, &line);
        return;
    }

    // LVGL masks every pixel in a diagonal's bounding rectangle, including
    // the empty space beside a long thin street. Narrow that rectangle per
    // non-overlapping band. Keep the original endpoints so antialiasing and
    // round caps remain identical, including where adjacent bands meet.
    const float slope = dx / dy;
    const float padding = static_cast<float>(line.width) + 2.0F;
    const float minimum_y = static_cast<float>(std::min(line.p1.y, line.p2.y));
    const float maximum_y = static_cast<float>(std::max(line.p1.y, line.p2.y));
    for(int32_t y = visible.y1; y <= visible.y2; y += band_height) {
        lv_area_t band = visible;
        band.y1 = y;
        band.y2 = std::min(y + band_height - 1, visible.y2);
        const float low = std::clamp(static_cast<float>(band.y1) - padding,
                                     minimum_y, maximum_y);
        const float high = std::clamp(static_cast<float>(band.y2) + padding,
                                      minimum_y, maximum_y);
        const float a = line.p1.x + slope * (low - line.p1.y);
        const float b = line.p1.x + slope * (high - line.p1.y);
        band.x1 = std::max(band.x1, static_cast<int32_t>(
            std::floor(std::min(a, b) - padding)));
        band.x2 = std::min(band.x2, static_cast<int32_t>(
            std::ceil(std::max(a, b) + padding)));
        if(band.x1 > band.x2) continue;
        // lv_draw_line copies this clip into its task before dispatching.
        layer->_clip_area = band;
        lv_draw_line(layer, &line);
    }
    layer->_clip_area = original_clip;
}

void draw_map_polyline(lv_event_t *event) {
    lv_obj_t *object = lv_event_get_target_obj(event);
    const auto code = lv_event_get_code(event);
    if(code == LV_EVENT_REFR_EXT_DRAW_SIZE) {
        auto *size = static_cast<int32_t *>(lv_event_get_param(event));
        *size = std::max(*size, lv_obj_get_style_line_width(object, LV_PART_MAIN));
        return;
    }
    if(code != LV_EVENT_DRAW_MAIN) return;
    const auto *polyline = static_cast<const MapPolyline *>(
        lv_event_get_user_data(event));
    if(polyline->points == nullptr || polyline->count < 2) return;
    lv_layer_t *layer = lv_event_get_layer(event);
    lv_area_t object_area;
    lv_obj_get_coords(object, &object_area);
    lv_draw_line_dsc_t line;
    lv_draw_line_dsc_init(&line);
    line.base.layer = layer;
    lv_obj_init_draw_line_dsc(object, LV_PART_MAIN, &line);
    for(std::uint16_t index = 1; index < polyline->count; ++index) {
        line.p1 = polyline->points[index - 1];
        line.p2 = polyline->points[index];
        line.p1.x += object_area.x1;
        line.p2.x += object_area.x1;
        line.p1.y += object_area.y1;
        line.p2.y += object_area.y1;
        draw_map_line(layer, line);
        line.round_start = 0;
    }
}

lv_obj_t *create_map_polyline(lv_obj_t *parent, MapPolyline &polyline) {
    lv_obj_t *object = lv_obj_create(parent);
    lv_obj_remove_style_all(object);
    lv_obj_remove_flag(object, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_remove_flag(object, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_user_data(object, &polyline);
    lv_obj_add_event_cb(object, draw_map_polyline, LV_EVENT_ALL, &polyline);
    return object;
}

void set_map_polyline_points(lv_obj_t *object, const lv_point_precise_t *points,
                            std::uint16_t count) {
    auto *polyline = static_cast<MapPolyline *>(lv_obj_get_user_data(object));
    polyline->points = points;
    polyline->count = count;
    lv_obj_invalidate(object);
}

bool apply_route_geometry_frame(bool rebind_lines = true) {
    if(ui.nav_route_point_count < 2) return false;
    bool pixels_changed = false;
    for(std::uint8_t i = 0; i < ui.nav_route_point_count; ++i) {
        const auto x = static_cast<lv_value_precise_t>(
            std::lround(ui.nav_route_x[i]));
        const auto y = static_cast<lv_value_precise_t>(
            std::lround(ui.nav_route_y[i]));
        pixels_changed = pixels_changed || ui.nav_route_points[i].x != x ||
                         ui.nav_route_points[i].y != y;
        ui.nav_route_points[i] = {x, y};
    }
    if(rebind_lines) {
        set_map_polyline_points(ui.nav_route_shadow, ui.nav_route_points,
                                   ui.nav_route_point_count);
        set_map_polyline_points(ui.nav_route, ui.nav_route_points,
                                   ui.nav_route_point_count);
    }
    return pixels_changed || rebind_lines;
}

bool apply_road_geometry_frame(bool rebind_lines = true) {
    if(ui.nav_road_point_count < 2 || ui.nav_road_polyline_count == 0) {
        return false;
    }
    bool pixels_changed = false;
    for(std::uint8_t i = 0; i < ui.nav_road_point_count; ++i) {
        const auto x = static_cast<lv_value_precise_t>(
            std::lround(ui.nav_road_x[i]));
        const auto y = static_cast<lv_value_precise_t>(
            std::lround(ui.nav_road_y[i]));
        pixels_changed = pixels_changed || ui.nav_road_points[i].x != x ||
                         ui.nav_road_points[i].y != y;
        ui.nav_road_points[i] = {x, y};
    }
    if(rebind_lines) {
        for(std::uint8_t i = 0; i < ui.nav_road_polyline_count; ++i) {
            const moto_ui_polyline_span_t span = ui.nav_road_spans[i];
            set_map_polyline_points(
                ui.nav_roads[i],
                &ui.nav_road_points[span.first_point_index],
                span.point_count);
        }
    }
    return pixels_changed || rebind_lines;
}

bool apply_building_geometry_frame(bool rebind_lines = true) {
    if(ui.nav_building_point_count < 3 ||
       ui.nav_building_footprint_count == 0) return false;
    bool pixels_changed = false;
    std::size_t packed_index = 0;
    for(std::uint8_t footprint_index = 0;
        footprint_index < ui.nav_building_footprint_count;
        ++footprint_index) {
        const moto_ui_building_span_t span =
            ui.nav_building_spans[footprint_index];
        for(std::uint8_t point_index = 0; point_index < span.point_count;
            ++point_index) {
            const std::size_t source = span.first_point_index + point_index;
            const auto x = static_cast<lv_value_precise_t>(
                std::lround(ui.nav_building_x[source]));
            const auto y = static_cast<lv_value_precise_t>(
                std::lround(ui.nav_building_y[source]));
            pixels_changed = pixels_changed ||
                ui.nav_building_points[packed_index].x != x ||
                ui.nav_building_points[packed_index].y != y;
            ui.nav_building_points[packed_index++] = {x, y};
        }
        // BLE omits the duplicate closing point; LVGL needs it explicitly.
        const auto closing =
            ui.nav_building_points[packed_index - span.point_count];
        pixels_changed = pixels_changed ||
            ui.nav_building_points[packed_index].x != closing.x ||
            ui.nav_building_points[packed_index].y != closing.y;
        ui.nav_building_points[packed_index] = closing;
        if(rebind_lines) {
            set_map_polyline_points(
                ui.nav_buildings[footprint_index],
                &ui.nav_building_points[packed_index - span.point_count],
                span.point_count + 1U);
        }
        ++packed_index;
    }
    return pixels_changed || rebind_lines;
}

void route_motion_tick(lv_timer_t *) {
    if(ui.nav_route_target_count < 2 || ui.nav_route_point_count < 2) return;
    // 0.39 at 25 ms has approximately the same smoothing time constant as
    // the old 0.56 at 40 ms, but supplies smaller and more frequent steps.
    // Screen coordinates need subpixel precision, not geographic doubles.
    // Float uses the ESP32-S3 FPU for every point in this 40 Hz hot loop.
    const float blend = ui.reduce_motion ? 1.0F : 0.39F;
    bool route_moved = false;
    for(std::uint8_t i = 0; i < ui.nav_route_point_count; ++i) {
        const float dx = ui.nav_route_target_x[i] - ui.nav_route_x[i];
        const float dy = ui.nav_route_target_y[i] - ui.nav_route_y[i];
        if(std::abs(dx) < 0.08F && std::abs(dy) < 0.08F) {
            ui.nav_route_x[i] = ui.nav_route_target_x[i];
            ui.nav_route_y[i] = ui.nav_route_target_y[i];
            continue;
        }
        ui.nav_route_x[i] += dx * blend;
        ui.nav_route_y[i] += dy * blend;
        route_moved = true;
    }
    bool roads_moved = false;
    for(std::uint8_t i = 0; i < ui.nav_road_point_count; ++i) {
        const float dx = ui.nav_road_target_x[i] - ui.nav_road_x[i];
        const float dy = ui.nav_road_target_y[i] - ui.nav_road_y[i];
        if(std::abs(dx) < 0.08F && std::abs(dy) < 0.08F) {
            ui.nav_road_x[i] = ui.nav_road_target_x[i];
            ui.nav_road_y[i] = ui.nav_road_target_y[i];
            continue;
        }
        ui.nav_road_x[i] += dx * blend;
        ui.nav_road_y[i] += dy * blend;
        roads_moved = true;
    }
    bool buildings_moved = false;
    for(std::uint8_t i = 0; i < ui.nav_building_point_count; ++i) {
        const float dx = ui.nav_building_target_x[i] - ui.nav_building_x[i];
        const float dy = ui.nav_building_target_y[i] - ui.nav_building_y[i];
        if(std::abs(dx) < 0.08F && std::abs(dy) < 0.08F) {
            ui.nav_building_x[i] = ui.nav_building_target_x[i];
            ui.nav_building_y[i] = ui.nav_building_target_y[i];
            continue;
        }
        ui.nav_building_x[i] += dx * blend;
        ui.nav_building_y[i] += dy * blend;
        buildings_moved = true;
    }
    // The line objects retain pointers to the mutable point arrays. Ordinary
    // animation therefore only changes those arrays and invalidates the one
    // common map layer. Rebinding every road/building used to invalidate the
    // same 466x232 region dozens of times per frame.
    bool pixels_changed = false;
    if(buildings_moved) {
        pixels_changed = apply_building_geometry_frame(false) || pixels_changed;
    }
    if(roads_moved) {
        pixels_changed = apply_road_geometry_frame(false) || pixels_changed;
    }
    if(route_moved) {
        pixels_changed = apply_route_geometry_frame(false) || pixels_changed;
    }
    if(pixels_changed) lv_obj_invalidate(ui.nav_map);
}

void update_road_geometry(const moto_ui_state_t *state) {
    const std::uint8_t point_count = std::min<std::uint8_t>(
        state->road_point_count, MOTO_UI_ROAD_POINT_CAPACITY);
    const std::uint8_t polyline_count = std::min<std::uint8_t>(
        state->road_polyline_count, MOTO_UI_ROAD_POLYLINE_CAPACITY);
    if(point_count < 2 || polyline_count == 0) {
        ui.nav_road_point_count = 0;
        ui.nav_road_polyline_count = 0;
        ui.nav_road_scene_revision = state->map_scene_revision;
        for(lv_obj_t *road : ui.nav_roads) {
            lv_obj_add_flag(road, LV_OBJ_FLAG_HIDDEN);
        }
        return;
    }

    bool spans_changed =
        ui.nav_road_scene_revision != state->map_scene_revision ||
        ui.nav_road_point_count != point_count ||
        ui.nav_road_polyline_count != polyline_count;
    for(std::uint8_t i = 0; i < point_count; ++i) {
        ui.nav_road_target_x[i] = state->road_points[i].x;
        ui.nav_road_target_y[i] = state->road_points[i].y;
    }
    for(std::uint8_t i = 0; i < polyline_count; ++i) {
        const moto_ui_polyline_span_t next = state->road_polylines[i];
        spans_changed = spans_changed ||
                        ui.nav_road_spans[i].first_point_index !=
                            next.first_point_index ||
                        ui.nav_road_spans[i].point_count != next.point_count ||
                        ui.nav_road_spans[i].road_class != next.road_class;
        ui.nav_road_spans[i] = next;
    }

    // A wide point can move more than 96 px during a perfectly ordinary fast
    // yaw. Treating screen-space distance as a route replacement made the
    // whole map jump. Only topology/revision changes snap; motion interpolates.
    const bool snap = spans_changed || ui.reduce_motion;
    ui.nav_road_point_count = point_count;
    ui.nav_road_polyline_count = polyline_count;
    ui.nav_road_scene_revision = state->map_scene_revision;
    if(snap) {
        for(std::uint8_t i = 0; i < point_count; ++i) {
            ui.nav_road_x[i] = ui.nav_road_target_x[i];
            ui.nav_road_y[i] = ui.nav_road_target_y[i];
        }
    }
    if(spans_changed) {
        for(std::uint8_t i = 0; i < MOTO_UI_ROAD_POLYLINE_CAPACITY; ++i) {
            if(i < polyline_count) {
                const std::uint8_t road_class = ui.nav_road_spans[i].road_class;
                const bool major = road_class <= 2U;
                const bool service = road_class >= 4U;
                lv_obj_set_style_line_width(
                    ui.nav_roads[i], px(major ? 4 : (service ? 2 : 3)), 0);
                lv_obj_set_style_line_color(
                    ui.nav_roads[i],
                    major ? kRoadMajor : (service ? kRoadMinor : kRoadGray), 0);
                lv_obj_remove_flag(ui.nav_roads[i], LV_OBJ_FLAG_HIDDEN);
            } else {
                lv_obj_add_flag(ui.nav_roads[i], LV_OBJ_FLAG_HIDDEN);
            }
        }
    }
    if(snap) apply_road_geometry_frame();
}


void update_building_geometry(const moto_ui_state_t *state) {
    const std::uint8_t point_count = std::min<std::uint8_t>(
        state->building_point_count, MOTO_UI_BUILDING_POINT_CAPACITY);
    const std::uint8_t footprint_count = std::min<std::uint8_t>(
        state->building_footprint_count,
        MOTO_UI_BUILDING_FOOTPRINT_CAPACITY);
    if(point_count < 3 || footprint_count == 0) {
        ui.nav_building_point_count = 0;
        ui.nav_building_footprint_count = 0;
        ui.nav_building_scene_revision = state->map_scene_revision;
        for(lv_obj_t *building : ui.nav_buildings) {
            lv_obj_add_flag(building, LV_OBJ_FLAG_HIDDEN);
        }
        return;
    }

    bool spans_changed =
        ui.nav_building_scene_revision != state->map_scene_revision ||
        ui.nav_building_point_count != point_count ||
        ui.nav_building_footprint_count != footprint_count;
    for(std::uint8_t i = 0; i < point_count; ++i) {
        ui.nav_building_target_x[i] = state->building_points[i].x;
        ui.nav_building_target_y[i] = state->building_points[i].y;
    }
    for(std::uint8_t i = 0; i < footprint_count; ++i) {
        const moto_ui_building_span_t next = state->building_footprints[i];
        spans_changed = spans_changed ||
                        ui.nav_building_spans[i].first_point_index !=
                            next.first_point_index ||
                        ui.nav_building_spans[i].point_count !=
                            next.point_count ||
                        ui.nav_building_spans[i].building_class !=
                            next.building_class;
        ui.nav_building_spans[i] = next;
    }

    const bool snap = spans_changed || ui.reduce_motion;
    ui.nav_building_point_count = point_count;
    ui.nav_building_footprint_count = footprint_count;
    ui.nav_building_scene_revision = state->map_scene_revision;
    if(snap) {
        for(std::uint8_t i = 0; i < point_count; ++i) {
            ui.nav_building_x[i] = ui.nav_building_target_x[i];
            ui.nav_building_y[i] = ui.nav_building_target_y[i];
        }
    }
    if(spans_changed) {
        for(std::uint8_t i = 0;
            i < MOTO_UI_BUILDING_FOOTPRINT_CAPACITY; ++i) {
            if(i < footprint_count) {
                const bool landmark =
                    ui.nav_building_spans[i].building_class == 1U;
                lv_obj_set_style_line_color(
                    ui.nav_buildings[i],
                    landmark ? kBuildingLandmark : kBuildingGray, 0);
                lv_obj_set_style_line_width(
                    ui.nav_buildings[i], px(landmark ? 2 : 1), 0);
                lv_obj_remove_flag(ui.nav_buildings[i], LV_OBJ_FLAG_HIDDEN);
            } else {
                lv_obj_add_flag(ui.nav_buildings[i], LV_OBJ_FLAG_HIDDEN);
            }
        }
    }
    if(snap) apply_building_geometry_frame();
}

void update_route_geometry(const moto_ui_state_t *state) {
    const std::uint8_t count = std::min<std::uint8_t>(
        state->route_point_count, MOTO_UI_ROUTE_POINT_CAPACITY);
    if(count < 2) {
        ui.nav_route_point_count = 0;
        ui.nav_route_target_count = 0;
        ui.nav_route_identity = state->route_identity;
        ui.nav_route_generation = state->route_generation;
        lv_obj_add_flag(ui.nav_route_shadow, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_route, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_marker, LV_OBJ_FLAG_HIDDEN);
        return;
    }

    for(std::uint8_t i = 0; i < count; ++i) {
        ui.nav_route_target_x[i] = state->route_points[i].x;
        ui.nav_route_target_y[i] = state->route_points[i].y;
    }

    // A new route or a wholesale reroute should appear immediately. Ordinary
    // GNSS/IMU updates are blended at 40 Hz so the road glides under the fixed
    // rider marker instead of jumping from one phone fix to the next.
    const bool snap = ui.nav_route_identity != state->route_identity ||
                      ui.nav_route_generation != state->route_generation ||
                      ui.nav_route_point_count != count || ui.reduce_motion;
    ui.nav_route_target_count = count;
    ui.nav_route_point_count = count;
    ui.nav_route_identity = state->route_identity;
    ui.nav_route_generation = state->route_generation;
    if(snap) {
        for(std::uint8_t i = 0; i < count; ++i) {
            ui.nav_route_x[i] = ui.nav_route_target_x[i];
            ui.nav_route_y[i] = ui.nav_route_target_y[i];
        }
    }

    lv_obj_remove_flag(ui.nav_route_shadow, LV_OBJ_FLAG_HIDDEN);
    lv_obj_remove_flag(ui.nav_route, LV_OBJ_FLAG_HIDDEN);
    lv_obj_remove_flag(ui.nav_marker, LV_OBJ_FLAG_HIDDEN);
    if(snap) apply_route_geometry_frame();
}

constexpr int mpx(int value) {
    return px((value * 85 + 50) / 100);
}

lv_point_precise_t arrow_base(const lv_point_precise_t& previous,
                              const lv_point_precise_t& tip,
                              double head_length = px(20.0)) {
    const double dx = static_cast<double>(tip.x - previous.x);
    const double dy = static_cast<double>(tip.y - previous.y);
    const double length = std::max(1.0, std::hypot(dx, dy));
    const double ux = dx / length;
    const double uy = dy / length;
    return {
        static_cast<lv_value_precise_t>(tip.x - ux * head_length),
        static_cast<lv_value_precise_t>(tip.y - uy * head_length),
    };
}

void draw_arrowhead(lv_layer_t *layer, const lv_area_t& area,
                    const lv_point_precise_t& previous,
                    const lv_point_precise_t& tip) {
    const double dx = static_cast<double>(tip.x - previous.x);
    const double dy = static_cast<double>(tip.y - previous.y);
    const double length = std::max(1.0, std::hypot(dx, dy));
    const double ux = dx / length;
    const double uy = dy / length;
    const auto base = arrow_base(previous, tip);
    const double wing = px(15.0);

    lv_draw_triangle_dsc_t triangle;
    lv_draw_triangle_dsc_init(&triangle);
    triangle.color = kWhite;
    triangle.opa = LV_OPA_COVER;
    triangle.p[0] = {
        static_cast<lv_value_precise_t>(area.x1 + tip.x),
        static_cast<lv_value_precise_t>(area.y1 + tip.y),
    };
    triangle.p[1] = {
        static_cast<lv_value_precise_t>(area.x1 + base.x - uy * wing),
        static_cast<lv_value_precise_t>(area.y1 + base.y + ux * wing),
    };
    triangle.p[2] = {
        static_cast<lv_value_precise_t>(area.x1 + base.x + uy * wing),
        static_cast<lv_value_precise_t>(area.y1 + base.y - ux * wing),
    };
    lv_draw_triangle(layer, &triangle);
}

void draw_maneuver_icon(lv_event_t *event) {
    lv_obj_t *object = lv_event_get_target_obj(event);
    lv_area_t area;
    lv_obj_get_coords(object, &area);
    lv_layer_t *layer = lv_event_get_layer(event);

    lv_point_precise_t points[8]{};
    int count = 0;
    switch(ui.nav_maneuver_type) {
        case MOTO_MANEUVER_RIGHT:
            points[0] = {mpx(34), mpx(102)};
            points[1] = {mpx(34), mpx(63)};
            points[2] = {mpx(55), mpx(42)};
            points[3] = {mpx(105), mpx(42)};
            count = 4;
            break;
        case MOTO_MANEUVER_LEFT:
            points[0] = {mpx(82), mpx(102)};
            points[1] = {mpx(82), mpx(63)};
            points[2] = {mpx(61), mpx(42)};
            points[3] = {mpx(11), mpx(42)};
            count = 4;
            break;
        case MOTO_MANEUVER_SLIGHT_RIGHT:
            points[0] = {mpx(36), mpx(102)};
            points[1] = {mpx(36), mpx(72)};
            points[2] = {mpx(96), mpx(12)};
            count = 3;
            break;
        case MOTO_MANEUVER_SLIGHT_LEFT:
            points[0] = {mpx(80), mpx(102)};
            points[1] = {mpx(80), mpx(72)};
            points[2] = {mpx(20), mpx(12)};
            count = 3;
            break;
        case MOTO_MANEUVER_UTURN:
            points[0] = {mpx(88), mpx(102)};
            points[1] = {mpx(88), mpx(50)};
            points[2] = {mpx(82), mpx(33)};
            points[3] = {mpx(69), mpx(23)};
            points[4] = {mpx(51), mpx(20)};
            points[5] = {mpx(34), mpx(27)};
            points[6] = {mpx(25), mpx(43)};
            points[7] = {mpx(25), mpx(84)};
            count = 8;
            break;
        case MOTO_MANEUVER_ROUNDABOUT: {
            lv_draw_line_dsc_t stem;
            lv_draw_line_dsc_init(&stem);
            stem.color = kWhite;
            stem.width = mpx(11);
            stem.round_start = 1;
            stem.round_end = 1;
            stem.p1 = {static_cast<lv_value_precise_t>(area.x1 + mpx(58)),
                       static_cast<lv_value_precise_t>(area.y1 + mpx(101))};
            stem.p2 = {static_cast<lv_value_precise_t>(area.x1 + mpx(58)),
                       static_cast<lv_value_precise_t>(area.y1 + mpx(79))};
            lv_draw_line(layer, &stem);

            lv_draw_arc_dsc_t circle;
            lv_draw_arc_dsc_init(&circle);
            circle.color = kWhite;
            circle.width = mpx(11);
            circle.rounded = 1;
            circle.center = {
                static_cast<int32_t>(area.x1 + mpx(58)),
                static_cast<int32_t>(area.y1 + mpx(53)),
            };
            circle.radius = mpx(27);
            circle.start_angle = 86;
            circle.end_angle = 326;
            lv_draw_arc(layer, &circle);

            const lv_point_precise_t previous = {mpx(69), mpx(24)};
            const lv_point_precise_t tip = {mpx(86), mpx(36)};
            draw_arrowhead(layer, area, previous, tip);
            return;
        }
        case MOTO_MANEUVER_ARRIVE: {
            lv_draw_line_dsc_t pole;
            lv_draw_line_dsc_init(&pole);
            pole.color = kGreen;
            pole.width = mpx(13);
            pole.round_start = 1;
            pole.round_end = 1;
            pole.p1 = {static_cast<lv_value_precise_t>(area.x1 + mpx(38)),
                       static_cast<lv_value_precise_t>(area.y1 + mpx(106))};
            pole.p2 = {static_cast<lv_value_precise_t>(area.x1 + mpx(38)),
                       static_cast<lv_value_precise_t>(area.y1 + mpx(12))};
            lv_draw_line(layer, &pole);

            lv_draw_triangle_dsc_t flag;
            lv_draw_triangle_dsc_init(&flag);
            flag.color = kGreen;
            flag.opa = LV_OPA_COVER;
            flag.p[0] = {
                static_cast<lv_value_precise_t>(area.x1 + mpx(44)),
                static_cast<lv_value_precise_t>(area.y1 + mpx(16)),
            };
            flag.p[1] = {
                static_cast<lv_value_precise_t>(area.x1 + mpx(112)),
                static_cast<lv_value_precise_t>(area.y1 + mpx(40)),
            };
            flag.p[2] = {
                static_cast<lv_value_precise_t>(area.x1 + mpx(44)),
                static_cast<lv_value_precise_t>(area.y1 + mpx(64)),
            };
            lv_draw_triangle(layer, &flag);
            return;
        }
        case MOTO_MANEUVER_STRAIGHT:
        default:
            points[0] = {mpx(58), mpx(103)};
            points[1] = {mpx(58), mpx(10)};
            count = 2;
            break;
    }

    lv_point_precise_t absolute[8]{};
    const lv_point_precise_t base = arrow_base(points[count - 2],
                                                points[count - 1]);
    for(int i = 0; i < count; ++i) {
        const lv_point_precise_t point = i == count - 1 ? base : points[i];
        absolute[i] = {
            static_cast<lv_value_precise_t>(area.x1 + point.x),
            static_cast<lv_value_precise_t>(area.y1 + point.y),
        };
    }
    lv_draw_line_dsc_t line;
    lv_draw_line_dsc_init(&line);
    line.color = kWhite;
    line.width = mpx(12);
    line.round_start = 1;
    line.round_end = 1;
    line.points = absolute;
    line.point_cnt = count;
    lv_draw_line(layer, &line);
    draw_arrowhead(layer, area, points[count - 2], points[count - 1]);
}

void update_maneuver(moto_maneuver_t maneuver) {
    if(ui.nav_maneuver_type == maneuver) return;
    ui.nav_maneuver_type = maneuver;
    lv_obj_invalidate(ui.nav_maneuver);
}

void draw_segment(lv_layer_t *layer, lv_color_t color, int width,
                  lv_opa_t opacity, const lv_point_precise_t *points,
                  int count) {
    lv_draw_line_dsc_t line;
    lv_draw_line_dsc_init(&line);
    line.color = color;
    line.width = width;
    line.opa = opacity;
    line.round_start = 1;
    line.round_end = 1;
    // LVGL's descriptor predates const-correct polyline inputs; the draw task
    // only reads the points for the duration of this call.
    line.points = const_cast<lv_point_precise_t *>(points);
    line.point_cnt = count;
    lv_draw_line(layer, &line);
}

void draw_disc(lv_layer_t *layer, int x, int y, int diameter,
               lv_color_t color, lv_opa_t opacity) {
    lv_draw_rect_dsc_t disc;
    lv_draw_rect_dsc_init(&disc);
    disc.radius = LV_RADIUS_CIRCLE;
    disc.bg_color = color;
    disc.bg_opa = opacity;
    disc.border_opa = LV_OPA_TRANSP;
    const lv_area_t area = {
        x - diameter / 2,
        y - diameter / 2,
        x + diameter / 2,
        y + diameter / 2,
    };
    lv_draw_rect(layer, &disc, &area);
}

void draw_phone_body(lv_layer_t *layer, const lv_area_t& area,
                     lv_color_t color, lv_opa_t opacity) {
    const lv_area_t phone = {
        area.x1 + px(49),
        area.y1 + px(25),
        area.x1 + px(101),
        area.y1 + px(121),
    };
    lv_draw_rect_dsc_t frame;
    lv_draw_rect_dsc_init(&frame);
    frame.radius = px(13);
    frame.bg_opa = LV_OPA_TRANSP;
    frame.border_color = color;
    frame.border_width = px(4);
    frame.border_opa = opacity;
    lv_draw_rect(layer, &frame, &phone);

    const lv_point_precise_t receiver[] = {
        {static_cast<lv_value_precise_t>(area.x1 + px(67)),
         static_cast<lv_value_precise_t>(area.y1 + px(36))},
        {static_cast<lv_value_precise_t>(area.x1 + px(83)),
         static_cast<lv_value_precise_t>(area.y1 + px(36))},
    };
    const lv_point_precise_t home[] = {
        {static_cast<lv_value_precise_t>(area.x1 + px(68)),
         static_cast<lv_value_precise_t>(area.y1 + px(110))},
        {static_cast<lv_value_precise_t>(area.x1 + px(82)),
         static_cast<lv_value_precise_t>(area.y1 + px(110))},
    };
    draw_segment(layer, color, px(3), opacity, receiver, 2);
    draw_segment(layer, color, px(3), opacity, home, 2);
}

void draw_connection_symbol(lv_event_t *event) {
    lv_obj_t *object = lv_event_get_target_obj(event);
    lv_area_t area;
    lv_obj_get_coords(object, &area);
    lv_layer_t *layer = lv_event_get_layer(event);
    const int center_x = area.x1 + px(75);
    const int center_y = area.y1 + px(73);
    const double phase = ui.lifecycle_phase_deg * kPi / 180.0;

    if(ui.lifecycle_visual == LifecycleVisual::Connected) {
        const int pulse = static_cast<int>(px(67) +
            std::lround((std::sin(phase) + 1.0) * px(3.0)));
        lv_draw_arc_dsc_t halo;
        lv_draw_arc_dsc_init(&halo);
        halo.color = kGreen;
        halo.width = px(3);
        halo.opa = LV_OPA_50;
        halo.rounded = 1;
        halo.center = {center_x, center_y};
        halo.radius = pulse;
        halo.start_angle = 0;
        halo.end_angle = 360;
        lv_draw_arc(layer, &halo);
        draw_disc(layer, center_x, center_y, px(92), kGreen, LV_OPA_COVER);
        const lv_point_precise_t check[] = {
            {static_cast<lv_value_precise_t>(area.x1 + px(53)),
             static_cast<lv_value_precise_t>(area.y1 + px(74))},
            {static_cast<lv_value_precise_t>(area.x1 + px(69)),
             static_cast<lv_value_precise_t>(area.y1 + px(89))},
            {static_cast<lv_value_precise_t>(area.x1 + px(99)),
             static_cast<lv_value_precise_t>(area.y1 + px(55))},
        };
        draw_segment(layer, kBlack, px(9), LV_OPA_COVER, check, 3);
        return;
    }

    if(ui.lifecycle_visual == LifecycleVisual::Ready ||
       ui.lifecycle_visual == LifecycleVisual::Planning) {
        const lv_point_precise_t route[] = {
            {static_cast<lv_value_precise_t>(area.x1 + px(34)),
             static_cast<lv_value_precise_t>(area.y1 + px(113))},
            {static_cast<lv_value_precise_t>(area.x1 + px(50)),
             static_cast<lv_value_precise_t>(area.y1 + px(91))},
            {static_cast<lv_value_precise_t>(area.x1 + px(80)),
             static_cast<lv_value_precise_t>(area.y1 + px(98))},
            {static_cast<lv_value_precise_t>(area.x1 + px(111)),
             static_cast<lv_value_precise_t>(area.y1 + px(48))},
        };
        draw_segment(layer, kGraphite, px(12), LV_OPA_COVER, route, 4);
        draw_segment(layer, kWhite, px(5), LV_OPA_COVER, route, 4);
        draw_disc(layer, route[0].x, route[0].y, px(16), kWhite,
                  LV_OPA_COVER);

        lv_draw_arc_dsc_t pin;
        lv_draw_arc_dsc_init(&pin);
        pin.color = kWhite;
        pin.width = px(5);
        pin.opa = LV_OPA_COVER;
        pin.rounded = 1;
        pin.center = {route[3].x, route[3].y};
        pin.radius = px(13);
        pin.start_angle = 0;
        pin.end_angle = 360;
        lv_draw_arc(layer, &pin);
        draw_disc(layer, route[3].x, route[3].y, px(7), kWhite,
                  LV_OPA_COVER);

        if(ui.lifecycle_visual == LifecycleVisual::Planning) {
            // A single travelling bead communicates progress without a
            // processor-heavy full-screen animation.
            const double t =
                static_cast<double>(ui.lifecycle_phase_deg % 120U) / 120.0;
            const int segment = std::min(2, static_cast<int>(t * 3.0));
            const double local = t * 3.0 - segment;
            const int x = static_cast<int>(std::lround(
                route[segment].x +
                (route[segment + 1].x - route[segment].x) * local));
            const int y = static_cast<int>(std::lround(
                route[segment].y +
                (route[segment + 1].y - route[segment].y) * local));
            draw_disc(layer, x, y, px(12), kWhite, LV_OPA_COVER);
        } else {
            const lv_opa_t ready_opa = static_cast<lv_opa_t>(
                150 + std::lround((std::sin(phase) + 1.0) * 40.0));
            draw_disc(layer, route[0].x, route[0].y, px(25), kWhite,
                      ready_opa);
        }
        return;
    }

    draw_phone_body(layer, area, kWhite, LV_OPA_COVER);
    const bool connecting =
        ui.lifecycle_visual == LifecycleVisual::PhoneConnecting;
    const int speed = connecting ? 2 : 1;
    for(int index = 0; index < 3; ++index) {
        lv_draw_arc_dsc_t scan;
        lv_draw_arc_dsc_init(&scan);
        scan.color = index == 0 ? kWhite : kQuiet;
        scan.width = px(index == 0 ? 4 : 3);
        scan.opa = static_cast<lv_opa_t>(220 - index * 55);
        scan.rounded = 1;
        scan.center = {center_x, center_y};
        scan.radius = px(66 - index * 7);
        const int start =
            (static_cast<int>(ui.lifecycle_phase_deg) * speed + index * 112) %
            360;
        scan.start_angle = start;
        scan.end_angle = start + (connecting ? 54 : 34);
        lv_draw_arc(layer, &scan);
    }
    const int orbit_x = static_cast<int>(
        std::lround(center_x + std::sin(phase * speed) * px(66.0)));
    const int orbit_y = static_cast<int>(
        std::lround(center_y - std::cos(phase * speed) * px(66.0)));
    draw_disc(layer, orbit_x, orbit_y, px(connecting ? 11 : 9), kWhite,
              LV_OPA_COVER);
}

void set_layer_opacity(void *object, int32_t opacity) {
    lv_obj_set_style_opa(static_cast<lv_obj_t *>(object), opacity, 0);
}

void apply_lifecycle_content(LifecycleVisual visual) {
    ui.lifecycle_visual = visual;
    const char *kicker = "MINIMAL GPS / ENLACE";
    const char *title = "";
    const char *subtitle = "";
    lv_color_t title_color = kWhite;
    switch(visual) {
        case LifecycleVisual::PhoneOffline:
            title = "CONECTAR APP";
            subtitle = "Abre la app en el telefono";
            break;
        case LifecycleVisual::PhoneConnecting:
            title = "CONECTANDO";
            subtitle = "Estableciendo conexion...";
            break;
        case LifecycleVisual::Connected:
            title = "CONECTADO";
            subtitle = "Conexion lista";
            title_color = kGreen;
            break;
        case LifecycleVisual::Ready:
            kicker = "MINIMAL GPS / LISTO";
            title = "LISTO PARA RODAR";
            subtitle = "Elige destino en el telefono";
            break;
        case LifecycleVisual::Planning:
            kicker = "MINIMAL GPS / RUTA";
            title = "CREANDO RUTA";
            subtitle = "Calculando recorrido...";
            break;
        case LifecycleVisual::Hidden:
            break;
    }
    lv_label_set_text(ui.nav_lifecycle_kicker, kicker);
    lv_label_set_text(ui.nav_lifecycle_title, title);
    lv_label_set_text(ui.nav_lifecycle_subtitle, subtitle);
    lv_obj_set_style_text_color(ui.nav_lifecycle_title, title_color, 0);
    lv_obj_set_style_text_color(ui.nav_lifecycle_subtitle,
                                visual == LifecycleVisual::Connected
                                    ? kGreen : kSoft,
                                0);
    lv_obj_invalidate(ui.nav_lifecycle_symbol);
}

void lifecycle_fade_in();

void lifecycle_fade_out_complete(lv_anim_t *) {
    if(ui.nav_lifecycle == nullptr) return;
    if(ui.lifecycle_target == LifecycleVisual::Hidden) {
        ui.lifecycle_visual = LifecycleVisual::Hidden;
        lv_obj_add_flag(ui.nav_lifecycle, LV_OBJ_FLAG_HIDDEN);
        lv_obj_set_style_opa(ui.nav_lifecycle, LV_OPA_COVER, 0);
        return;
    }
    apply_lifecycle_content(ui.lifecycle_target);
    lifecycle_fade_in();
}

void lifecycle_fade_in() {
    lv_obj_remove_flag(ui.nav_lifecycle, LV_OBJ_FLAG_HIDDEN);
    lv_obj_set_style_opa(ui.nav_lifecycle, LV_OPA_TRANSP, 0);
    lv_anim_t fade;
    lv_anim_init(&fade);
    lv_anim_set_var(&fade, ui.nav_lifecycle);
    lv_anim_set_exec_cb(&fade, set_layer_opacity);
    lv_anim_set_values(&fade, LV_OPA_TRANSP, LV_OPA_COVER);
    lv_anim_set_duration(&fade, 220);
    lv_anim_set_path_cb(&fade, lv_anim_path_ease_out);
    lv_anim_start(&fade);
}

void transition_lifecycle(LifecycleVisual next) {
    if(ui.nav_lifecycle == nullptr) return;
    if(next == ui.lifecycle_target &&
       (next == ui.lifecycle_visual ||
        lv_obj_has_flag(ui.nav_lifecycle, LV_OBJ_FLAG_HIDDEN))) {
        return;
    }
    ui.lifecycle_target = next;
    lv_anim_delete(ui.nav_lifecycle, set_layer_opacity);
    if(ui.reduce_motion) {
        if(next == LifecycleVisual::Hidden) {
            ui.lifecycle_visual = LifecycleVisual::Hidden;
            lv_obj_add_flag(ui.nav_lifecycle, LV_OBJ_FLAG_HIDDEN);
        } else {
            apply_lifecycle_content(next);
            lv_obj_remove_flag(ui.nav_lifecycle, LV_OBJ_FLAG_HIDDEN);
            lv_obj_set_style_opa(ui.nav_lifecycle, LV_OPA_COVER, 0);
        }
        return;
    }
    if(ui.lifecycle_visual == LifecycleVisual::Hidden ||
       lv_obj_has_flag(ui.nav_lifecycle, LV_OBJ_FLAG_HIDDEN)) {
        if(next == LifecycleVisual::Hidden) return;
        apply_lifecycle_content(next);
        lifecycle_fade_in();
        return;
    }

    lv_anim_t fade;
    lv_anim_init(&fade);
    lv_anim_set_var(&fade, ui.nav_lifecycle);
    lv_anim_set_exec_cb(&fade, set_layer_opacity);
    lv_anim_set_values(&fade,
                       lv_obj_get_style_opa(ui.nav_lifecycle, LV_PART_MAIN),
                       LV_OPA_TRANSP);
    lv_anim_set_duration(&fade, 140);
    lv_anim_set_path_cb(&fade, lv_anim_path_ease_in);
    lv_anim_set_completed_cb(&fade, lifecycle_fade_out_complete);
    lv_anim_start(&fade);
}

LifecycleVisual desired_lifecycle_visual() {
    if(ui.demo_active) {
        return LifecycleVisual::Hidden;
    }
    if(ui.phone_connection == MOTO_UI_PHONE_OFFLINE) {
        return LifecycleVisual::PhoneOffline;
    }
    if(ui.phone_connection == MOTO_UI_PHONE_CONNECTING) {
        return LifecycleVisual::PhoneConnecting;
    }
    if(ui.lifecycle_success_active) {
        return LifecycleVisual::Connected;
    }
    if(ui.navigation_has_guidance) {
        return LifecycleVisual::Hidden;
    }
    if(ui.navigation_route_request_in_flight) {
        return LifecycleVisual::Planning;
    }
    return LifecycleVisual::Ready;
}

void refresh_lifecycle() {
    transition_lifecycle(desired_lifecycle_visual());
}

void lifecycle_tick(lv_timer_t *) {
    if(ui.reduce_motion || ui.nav_lifecycle_symbol == nullptr ||
       ui.lifecycle_visual == LifecycleVisual::Hidden) {
        return;
    }
    const std::uint16_t step =
        ui.lifecycle_visual == LifecycleVisual::PhoneConnecting ? 9U : 5U;
    ui.lifecycle_phase_deg =
        static_cast<std::uint16_t>((ui.lifecycle_phase_deg + step) % 360U);
    lv_obj_invalidate(ui.nav_lifecycle_symbol);
}

void connection_success_timeout(lv_timer_t *timer) {
    lv_timer_pause(timer);
    ui.lifecycle_success_active = false;
    refresh_lifecycle();
}

void set_navigation_guidance_visible(bool visible) {
    lv_obj_t *objects[] = {
        ui.nav_maneuver,
        ui.nav_distance,
        ui.nav_unit,
        ui.nav_progress,
    };
    for(lv_obj_t *object : objects) {
        if(visible) {
            lv_obj_remove_flag(object, LV_OBJ_FLAG_HIDDEN);
        } else {
            lv_obj_add_flag(object, LV_OBJ_FLAG_HIDDEN);
        }
    }
    if(!visible) {
        lv_obj_add_flag(ui.nav_limit, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_speed_value, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_speed_unit, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_trip_info, LV_OBJ_FLAG_HIDDEN);
    }
}

void format_distance_text(std::uint32_t meters, char *out, std::size_t cap) {
    if(meters >= 100'000U) {
        std::snprintf(out, cap, "%u km", static_cast<unsigned>(meters / 1'000U));
    } else if(meters >= 1'000U) {
        std::snprintf(out, cap, "%.1f km", meters / 1'000.0);
    } else {
        std::snprintf(out, cap, "%u m", static_cast<unsigned>(meters));
    }
}

void format_duration_text(std::uint32_t seconds, char *out, std::size_t cap) {
    if(seconds >= 3'600U) {
        const unsigned hours = static_cast<unsigned>(seconds / 3'600U);
        const unsigned mins = static_cast<unsigned>((seconds % 3'600U) / 60U);
        std::snprintf(out, cap, "%uh %02um", hours, mins);
    } else {
        const unsigned mins = std::max(1U, static_cast<unsigned>((seconds + 30U) / 60U));
        std::snprintf(out, cap, "%u min", mins);
    }
}

void update_nav_status(const moto_ui_state_t *state) {
    const char *text = "";
    lv_color_t color = kQuiet;
    if(ui.demo_active) {
        lv_obj_set_style_text_font(ui.nav_status, &lv_font_montserrat_16, 0);
        lv_obj_set_width(ui.nav_status, px(220));
        lv_obj_align(ui.nav_status, LV_ALIGN_TOP_MID, 0, px(16));
        lv_label_set_text(ui.nav_status, "MODO DEMO");
        lv_obj_set_style_text_color(ui.nav_status, kSoft, 0);
        return;
    }
    if(state->mode != MOTO_UI_ARRIVED && state->route_point_count < 2) {
        // Empty navigation states are rendered by the full lifecycle surface,
        // never by a tiny diagnostic caption floating in a black screen.
        lv_label_set_text(ui.nav_status, "");
        return;
    }
    if(state->mode == MOTO_UI_ARRIVED) {
        lv_obj_set_style_text_font(ui.nav_status, &lv_font_montserrat_28, 0);
        lv_obj_set_width(ui.nav_status, px(340));
        lv_obj_align(ui.nav_status, LV_ALIGN_TOP_MID, 0, px(20));
        lv_label_set_text(ui.nav_status, "LLEGASTE!");
        lv_obj_set_style_text_color(ui.nav_status, kGreen, 0);
        return;
    }
    lv_obj_set_style_text_font(ui.nav_status, &lv_font_montserrat_16, 0);
    lv_obj_set_width(ui.nav_status, px(220));
    lv_obj_align(ui.nav_status, LV_ALIGN_TOP_MID, 0, px(16));
    switch(state->mode) {
        case MOTO_UI_ACQUIRING_FIX: text = "BUSCANDO GPS"; color = kAmber; break;
        case MOTO_UI_REROUTING: text = "RECALCULANDO"; color = kRed; break;
        case MOTO_UI_OFFLINE: text = "RUTA CACHE"; color = kQuiet; break;
        case MOTO_UI_ARRIVED: text = "LLEGASTE!"; color = kGreen; break;
        case MOTO_UI_NAVIGATING:
            if(state->online == 0) text = "SIN RED";
            break;
    }
    lv_label_set_text(ui.nav_status, text);
    lv_obj_set_style_text_color(ui.nav_status, color, 0);
}

void update_navigation(const moto_ui_state_t *state) {
    update_building_geometry(state);
    update_road_geometry(state);
    update_route_geometry(state);
    update_maneuver(state->maneuver);
    update_nav_status(state);

    // Never suggest "go straight for 0 m" while there is no route. Waiting is
    // a connection state, not actionable navigation guidance.
    const bool has_guidance = ui.demo_active ||
                              state->mode == MOTO_UI_ARRIVED ||
                              state->route_point_count >= 2;
    ui.navigation_has_guidance = has_guidance;
    ui.navigation_route_request_in_flight =
        state->route_request_in_flight != 0;
    set_navigation_guidance_visible(has_guidance);
    refresh_lifecycle();
    if(!has_guidance) return;

    char value[16];
    const char *unit = "m";
    if(state->distance_to_maneuver_m >= 10'000U) {
        std::snprintf(value, sizeof(value), "%u",
                      static_cast<unsigned>(state->distance_to_maneuver_m / 1'000U));
        unit = "km";
    } else if(state->distance_to_maneuver_m >= 1'000U) {
        std::snprintf(value, sizeof(value), "%.1f",
                      state->distance_to_maneuver_m / 1'000.0);
        unit = "km";
    } else {
        std::snprintf(value, sizeof(value), "%u",
                      static_cast<unsigned>(state->distance_to_maneuver_m));
    }
    if(state->mode == MOTO_UI_ARRIVED) {
        std::snprintf(value, sizeof(value), "FIN");
        unit = "";
    }
    lv_label_set_text(ui.nav_distance, value);
    lv_label_set_text(ui.nav_unit, unit);
    // This number is never the total trip distance. Its physical attachment to
    // the maneuver glyph makes that meaning clear without an explanatory label.
    lv_obj_align(ui.nav_distance, LV_ALIGN_TOP_LEFT, px(142), px(234));
    lv_obj_align_to(ui.nav_unit, ui.nav_distance, LV_ALIGN_OUT_RIGHT_BOTTOM,
                    px(5), px(-7));

    lv_arc_set_value(ui.nav_progress,
                     std::min<int>(100, state->route_progress_percent));
    lv_obj_set_style_arc_color(ui.nav_progress, traffic_color(state->traffic),
                               LV_PART_INDICATOR);

    if(state->mode == MOTO_UI_ARRIVED) {
        lv_obj_add_flag(ui.nav_limit, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_speed_value, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_speed_unit, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_trip_info, LV_OBJ_FLAG_HIDDEN);
    } else if(state->speed_limit_kph > 0) {
        char limit[8];
        std::snprintf(limit, sizeof(limit), "%u",
                      static_cast<unsigned>(state->speed_limit_kph));
        lv_label_set_text(ui.nav_limit_value, limit);
        lv_obj_remove_flag(ui.nav_limit, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_speed_value, LV_OBJ_FLAG_HIDDEN);
        lv_obj_add_flag(ui.nav_speed_unit, LV_OBJ_FLAG_HIDDEN);
    } else {
        lv_obj_add_flag(ui.nav_limit, LV_OBJ_FLAG_HIDDEN);
        char speed_str[12];
        std::snprintf(speed_str, sizeof(speed_str), "%u",
                      static_cast<unsigned>(state->speed_kph));
        lv_label_set_text(ui.nav_speed_value, speed_str);
        lv_obj_align(ui.nav_speed_value, LV_ALIGN_TOP_MID, px(102), px(234));
        lv_obj_align(ui.nav_speed_unit, LV_ALIGN_TOP_MID, px(102), px(266));
        lv_obj_remove_flag(ui.nav_speed_value, LV_OBJ_FLAG_HIDDEN);
        lv_obj_remove_flag(ui.nav_speed_unit, LV_OBJ_FLAG_HIDDEN);
    }

    if(state->mode != MOTO_UI_ARRIVED &&
       (state->remaining_distance_m > 0 || state->remaining_time_s > 0)) {
        char dist_buf[20];
        char eta_buf[20];
        char trip_buf[48];
        format_distance_text(state->remaining_distance_m, dist_buf, sizeof(dist_buf));
        if(state->remaining_time_s > 0) {
            format_duration_text(state->remaining_time_s, eta_buf, sizeof(eta_buf));
            std::snprintf(trip_buf, sizeof(trip_buf), "%s  |  %s", dist_buf, eta_buf);
        } else {
            std::snprintf(trip_buf, sizeof(trip_buf), "%s", dist_buf);
        }
        lv_label_set_text(ui.nav_trip_info, trip_buf);
        lv_obj_remove_flag(ui.nav_trip_info, LV_OBJ_FLAG_HIDDEN);
    } else {
        lv_obj_add_flag(ui.nav_trip_info, LV_OBJ_FLAG_HIDDEN);
    }
}

void update_speedometer(const moto_ui_state_t *state) {
    char value[8];
    std::snprintf(value, sizeof(value), "%u",
                  static_cast<unsigned>(state->speed_kph));
    lv_label_set_text(ui.speed_value, value);
    lv_obj_align(ui.speed_value, LV_ALIGN_CENTER, 0, px(-8));

    const bool over_limit = state->speed_limit_kph > 0 &&
                            state->speed_kph > state->speed_limit_kph;
    const lv_color_t active_color =
        (over_limit || state->speed_kph >= 120U)
            ? kRed
            : (state->speed_kph >= 90U ? kAmber : kIce);
    lv_obj_set_style_arc_color(ui.speed_arc, active_color, LV_PART_INDICATOR);
    lv_arc_set_value(ui.speed_arc, std::min<int>(160, state->speed_kph));
    for(int i = 0; i < kSpeedTickCount; ++i) {
        const bool active = state->speed_kph >= static_cast<unsigned>(i * 10);
        lv_obj_set_style_line_color(ui.speed_ticks[i],
                                    active ? active_color : kGraphite, 0);
    }

    char pill[36];
    lv_color_t pill_color = kSoft;
    if(ui.demo_active) {
        std::snprintf(pill, sizeof(pill), "MODO DEMO");
        pill_color = kIce;
    } else if(state->mode == MOTO_UI_ARRIVED) {
        std::snprintf(pill, sizeof(pill), "LLEGASTE!");
        pill_color = kGreen;
    } else if(state->mode == MOTO_UI_REROUTING) {
        std::snprintf(pill, sizeof(pill), "RECALCULANDO");
        pill_color = kRed;
    } else if(state->route_point_count >= 2 && state->remaining_distance_m > 0) {
        char dist_buf[16];
        format_distance_text(state->remaining_distance_m, dist_buf, sizeof(dist_buf));
        std::snprintf(pill, sizeof(pill), "EN RUTA  %s", dist_buf);
        pill_color = kGreen;
    } else if(ui.phone_connection == MOTO_UI_PHONE_ONLINE) {
        std::snprintf(pill, sizeof(pill), "SIN RUTA");
        pill_color = kQuiet;
    } else {
        std::snprintf(pill, sizeof(pill), "SIN CONEXION");
        pill_color = kQuiet;
    }
    lv_label_set_text(ui.speed_trip_label, pill);
    lv_obj_set_style_text_color(ui.speed_trip_label, pill_color, 0);
}

void create_page_dots() {
    for(int i = 0; i < MOTO_UI_PAGE_COUNT; ++i) {
        ui.page_dots[i] = lv_obj_create(ui.screen);
        lv_obj_remove_style_all(ui.page_dots[i]);
        lv_obj_set_size(ui.page_dots[i], px(5), px(5));
        lv_obj_set_y(ui.page_dots[i], px(342));
        lv_obj_set_style_bg_opa(ui.page_dots[i], LV_OPA_COVER, 0);
        lv_obj_set_style_radius(ui.page_dots[i], px(3), 0);
        lv_obj_clear_flag(ui.page_dots[i], LV_OBJ_FLAG_CLICKABLE);
    }
    ui.page_dots_timer = lv_timer_create(hide_page_dots,
                                         kPageDotsVisibleMs, nullptr);
    update_page_dots();
    reveal_page_dots();
}

void create_navigation_page() {
    lv_obj_t *page = ui.pages[MOTO_UI_PAGE_NAVIGATION];
    ui.nav_map = make_layer(page);
    // The map is the topmost hit target across most of the navigation page.
    // Forward swipe gestures to the page/screen. Local demo activation is not
    // bound to a long press: a glove, mount or palm must never replace active
    // phone guidance with the built-in fixture while riding.
    lv_obj_add_flag(ui.nav_map, LV_OBJ_FLAG_EVENT_BUBBLE);
    lv_obj_add_flag(ui.nav_map, LV_OBJ_FLAG_GESTURE_BUBBLE);
    lv_obj_set_height(ui.nav_map, px(232));

    // Real building footprints are quiet closed outlines beneath both roads
    // and the selected route. No inferred rectangles or decorative fill is
    // generated on-device.
    for(std::uint8_t i = 0;
        i < MOTO_UI_BUILDING_FOOTPRINT_CAPACITY; ++i) {
        ui.nav_buildings[i] = create_map_polyline(ui.nav_map,
                                                  ui.nav_building_lines[i]);
        lv_obj_set_size(ui.nav_buildings[i], MOTO_UI_CANVAS_WIDTH, px(232));
        lv_obj_set_style_line_width(ui.nav_buildings[i], px(1), 0);
        lv_obj_set_style_line_color(ui.nav_buildings[i], kBuildingGray, 0);
        lv_obj_set_style_line_opa(ui.nav_buildings[i], LV_OPA_COVER, 0);
        lv_obj_set_style_line_rounded(ui.nav_buildings[i], false, 0);
        lv_obj_add_flag(ui.nav_buildings[i], LV_OBJ_FLAG_HIDDEN);
    }

    // Quiet, real street context sits behind the selected route. Each road is
    // its own LVGL line so disconnected streets are never joined by a fake
    // diagonal. The bundled Jinan fixture uses all eight bounded slots; a
    // future online provider must simplify its response to the same limit.
    for(std::uint8_t i = 0; i < MOTO_UI_ROAD_POLYLINE_CAPACITY; ++i) {
        ui.nav_roads[i] = create_map_polyline(ui.nav_map, ui.nav_road_lines[i]);
        lv_obj_set_size(ui.nav_roads[i], MOTO_UI_CANVAS_WIDTH, px(232));
        lv_obj_set_style_line_width(ui.nav_roads[i], px(3), 0);
        lv_obj_set_style_line_color(ui.nav_roads[i], kRoadGray, 0);
        lv_obj_set_style_line_opa(ui.nav_roads[i], LV_OPA_COVER, 0);
        lv_obj_set_style_line_rounded(ui.nav_roads[i], true, 0);
        lv_obj_add_flag(ui.nav_roads[i], LV_OBJ_FLAG_HIDDEN);
    }

    ui.nav_route_shadow = create_map_polyline(ui.nav_map, ui.nav_route_shadow_line);
    lv_obj_set_size(ui.nav_route_shadow, MOTO_UI_CANVAS_WIDTH, px(232));
    lv_obj_set_style_line_width(ui.nav_route_shadow, px(13), 0);
    lv_obj_set_style_line_color(ui.nav_route_shadow, kGraphite, 0);
    lv_obj_set_style_line_rounded(ui.nav_route_shadow, true, 0);
    ui.nav_route = create_map_polyline(ui.nav_map, ui.nav_route_line);
    lv_obj_set_size(ui.nav_route, MOTO_UI_CANVAS_WIDTH, px(232));
    lv_obj_set_style_line_width(ui.nav_route, px(6), 0);
    lv_obj_set_style_line_color(ui.nav_route, kWhite, 0);
    lv_obj_set_style_line_rounded(ui.nav_route, true, 0);
    ui.nav_route_motion_timer = lv_timer_create(route_motion_tick,
                                                 kRouteMotionFrameMs,
                                                 nullptr);

    ui.nav_marker = lv_obj_create(ui.nav_map);
    lv_obj_remove_style_all(ui.nav_marker);
    lv_obj_set_size(ui.nav_marker, px(35), px(37));
    lv_obj_set_pos(ui.nav_marker, px(163), px(177));
    lv_obj_clear_flag(ui.nav_marker, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_event_cb(ui.nav_marker, draw_vehicle_marker,
                        LV_EVENT_DRAW_MAIN_END, nullptr);

    ui.nav_status = make_label(page, &lv_font_montserrat_16, kAmber, "");
    lv_obj_set_width(ui.nav_status, px(220));
    lv_obj_set_style_text_align(ui.nav_status, LV_TEXT_ALIGN_CENTER, 0);
    lv_obj_align(ui.nav_status, LV_ALIGN_TOP_MID, 0, px(16));

    // The next action is the navigation page's single visual hero. The short
    // road window above is deliberately quieter and contains no fake side
    // streets; this standard symbol must be understood in one glance.
    ui.nav_maneuver = lv_obj_create(page);
    lv_obj_remove_style_all(ui.nav_maneuver);
    ui.nav_maneuver_type = MOTO_MANEUVER_STRAIGHT;
    lv_obj_set_size(ui.nav_maneuver, px(99), px(92));
    lv_obj_set_pos(ui.nav_maneuver, px(44), px(218));
    lv_obj_clear_flag(ui.nav_maneuver, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_event_cb(ui.nav_maneuver, draw_maneuver_icon,
                        LV_EVENT_DRAW_MAIN_END, nullptr);

    ui.nav_distance = make_label(page, &lv_font_montserrat_48, kWhite, "300");
    ui.nav_unit = make_label(page, &lv_font_montserrat_20, kQuiet, "m");

    ui.nav_limit = lv_obj_create(page);
    lv_obj_set_size(ui.nav_limit, px(58), px(58));
    lv_obj_set_pos(ui.nav_limit, px(252), px(234));
    lv_obj_set_style_radius(ui.nav_limit, LV_RADIUS_CIRCLE, 0);
    lv_obj_set_style_bg_color(ui.nav_limit, kWhite, 0);
    lv_obj_set_style_bg_opa(ui.nav_limit, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(ui.nav_limit, kRed, 0);
    lv_obj_set_style_border_width(ui.nav_limit, px(6), 0);
    lv_obj_set_style_pad_all(ui.nav_limit, 0, 0);
    lv_obj_clear_flag(ui.nav_limit, LV_OBJ_FLAG_CLICKABLE);
    ui.nav_limit_value = make_label(ui.nav_limit, &lv_font_montserrat_28, kBlack, "70");
    lv_obj_center(ui.nav_limit_value);

    ui.nav_speed_value = make_label(page, &lv_font_montserrat_28, kIce, "0");
    lv_obj_set_width(ui.nav_speed_value, px(76));
    lv_obj_set_style_text_align(ui.nav_speed_value, LV_TEXT_ALIGN_CENTER, 0);
    lv_obj_align(ui.nav_speed_value, LV_ALIGN_TOP_MID, px(102), px(234));

    ui.nav_speed_unit = make_label(page, &lv_font_montserrat_16, kQuiet, "km/h");
    lv_obj_set_width(ui.nav_speed_unit, px(76));
    lv_obj_set_style_text_align(ui.nav_speed_unit, LV_TEXT_ALIGN_CENTER, 0);
    lv_obj_align(ui.nav_speed_unit, LV_ALIGN_TOP_MID, px(102), px(266));

    ui.nav_trip_info = make_label(page, &lv_font_montserrat_16, kSoft, "");
    lv_obj_set_width(ui.nav_trip_info, px(200));
    lv_obj_set_style_text_align(ui.nav_trip_info, LV_TEXT_ALIGN_CENTER, 0);
    lv_obj_align(ui.nav_trip_info, LV_ALIGN_TOP_MID, 0, px(295));

    ui.nav_progress = lv_arc_create(page);
    lv_obj_set_size(ui.nav_progress, px(308), px(308));
    lv_obj_center(ui.nav_progress);
    lv_arc_set_rotation(ui.nav_progress, 48);
    lv_arc_set_bg_angles(ui.nav_progress, 0, 84);
    lv_arc_set_range(ui.nav_progress, 0, 100);
    lv_arc_set_value(ui.nav_progress, 24);
    lv_obj_remove_style(ui.nav_progress, nullptr, LV_PART_KNOB);
    lv_obj_clear_flag(ui.nav_progress, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_style_arc_width(ui.nav_progress, px(3), LV_PART_MAIN);
    lv_obj_set_style_arc_color(ui.nav_progress, kGraphite, LV_PART_MAIN);
    lv_obj_set_style_arc_width(ui.nav_progress, px(4), LV_PART_INDICATOR);
    lv_obj_set_style_arc_color(ui.nav_progress, kIce, LV_PART_INDICATOR);
    lv_obj_move_to_index(ui.nav_progress, 0);

    // Connection lifecycle overlay. The composition follows the same circular
    // safe area as the navigation instrument and intentionally uses one hero
    // symbol instead of a dashboard of technical status labels.
    ui.nav_lifecycle = make_layer(page);
    lv_obj_set_style_bg_color(ui.nav_lifecycle, kBlack, 0);
    lv_obj_set_style_bg_opa(ui.nav_lifecycle, LV_OPA_COVER, 0);
    lv_obj_add_flag(ui.nav_lifecycle, LV_OBJ_FLAG_EVENT_BUBBLE);
    lv_obj_add_flag(ui.nav_lifecycle, LV_OBJ_FLAG_GESTURE_BUBBLE);

    ui.nav_lifecycle_kicker = make_label(
        ui.nav_lifecycle, &lv_font_montserrat_16, kQuiet,
        "MINIMAL GPS / ENLACE");
    lv_obj_set_style_text_letter_space(ui.nav_lifecycle_kicker, px(2), 0);
    lv_obj_align(ui.nav_lifecycle_kicker, LV_ALIGN_TOP_MID, 0, px(39));

    ui.nav_lifecycle_symbol = lv_obj_create(ui.nav_lifecycle);
    lv_obj_remove_style_all(ui.nav_lifecycle_symbol);
    lv_obj_set_size(ui.nav_lifecycle_symbol, px(150), px(150));
    lv_obj_align(ui.nav_lifecycle_symbol, LV_ALIGN_TOP_MID, 0, px(61));
    lv_obj_clear_flag(ui.nav_lifecycle_symbol, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_add_event_cb(ui.nav_lifecycle_symbol, draw_connection_symbol,
                        LV_EVENT_DRAW_MAIN_END, nullptr);

    ui.nav_lifecycle_title = make_label(
        ui.nav_lifecycle, &lv_font_montserrat_28, kWhite, "CONECTAR APP");
    lv_obj_set_width(ui.nav_lifecycle_title, px(310));
    lv_obj_set_style_text_align(ui.nav_lifecycle_title,
                                LV_TEXT_ALIGN_CENTER, 0);
    lv_obj_set_style_text_letter_space(ui.nav_lifecycle_title, px(2), 0);
    lv_obj_align(ui.nav_lifecycle_title, LV_ALIGN_TOP_MID, 0, px(231));

    ui.nav_lifecycle_subtitle = make_label(
        ui.nav_lifecycle, &lv_font_montserrat_16, kSoft,
        "Abre la app en el telefono");
    lv_obj_set_width(ui.nav_lifecycle_subtitle, px(280));
    lv_obj_set_style_text_align(ui.nav_lifecycle_subtitle,
                                LV_TEXT_ALIGN_CENTER, 0);
    lv_obj_align(ui.nav_lifecycle_subtitle, LV_ALIGN_TOP_MID, 0, px(278));

    ui.nav_lifecycle_timer = lv_timer_create(lifecycle_tick, 40, nullptr);
    ui.nav_success_timer = lv_timer_create(connection_success_timeout,
                                            kConnectionSuccessHoldMs,
                                            nullptr);
    lv_timer_pause(ui.nav_success_timer);
    apply_lifecycle_content(LifecycleVisual::PhoneOffline);
    ui.lifecycle_target = LifecycleVisual::PhoneOffline;
}

void create_speed_page() {
    lv_obj_t *page = ui.pages[MOTO_UI_PAGE_SPEED];

    ui.speed_arc = lv_arc_create(page);
    lv_obj_set_size(ui.speed_arc, px(312), px(312));
    lv_obj_center(ui.speed_arc);
    lv_arc_set_rotation(ui.speed_arc, 138);
    lv_arc_set_bg_angles(ui.speed_arc, 0, 264);
    lv_arc_set_range(ui.speed_arc, 0, 160);
    lv_obj_remove_style(ui.speed_arc, nullptr, LV_PART_KNOB);
    lv_obj_clear_flag(ui.speed_arc, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_style_arc_width(ui.speed_arc, px(5), LV_PART_MAIN);
    lv_obj_set_style_arc_color(ui.speed_arc, kGraphite, LV_PART_MAIN);
    lv_obj_set_style_arc_width(ui.speed_arc, px(7), LV_PART_INDICATOR);
    lv_obj_set_style_arc_color(ui.speed_arc, kIce, LV_PART_INDICATOR);

    for(int i = 0; i < kSpeedTickCount; ++i) {
        const double angle = (138.0 + i * (264.0 / (kSpeedTickCount - 1))) * kPi / 180.0;
        const double inner = px(i % 2 == 0 ? 132.0 : 136.0);
        ui.speed_tick_points[i][0] = {
            static_cast<lv_value_precise_t>(px(180.0) + std::cos(angle) * px(142.0)),
            static_cast<lv_value_precise_t>(px(180.0) + std::sin(angle) * px(142.0)),
        };
        ui.speed_tick_points[i][1] = {
            static_cast<lv_value_precise_t>(px(180.0) + std::cos(angle) * inner),
            static_cast<lv_value_precise_t>(px(180.0) + std::sin(angle) * inner),
        };
        ui.speed_ticks[i] = lv_line_create(page);
        lv_obj_set_size(ui.speed_ticks[i], MOTO_UI_CANVAS_WIDTH,
                        MOTO_UI_CANVAS_HEIGHT);
        lv_line_set_points_mutable(ui.speed_ticks[i], ui.speed_tick_points[i], 2);
        lv_obj_set_style_line_width(ui.speed_ticks[i], px(i % 2 == 0 ? 3 : 2), 0);
        lv_obj_set_style_line_color(ui.speed_ticks[i], kGraphite, 0);
    }

    lv_obj_t *title = make_label(page, &lv_font_montserrat_16, kQuiet, "VELOCIDAD");
    lv_obj_set_style_text_letter_space(title, px(3), 0);
    lv_obj_align(title, LV_ALIGN_TOP_MID, 0, px(84));

    ui.speed_value = make_label(page, &lv_font_montserrat_48, kWhite, "0");
    lv_obj_align(ui.speed_value, LV_ALIGN_CENTER, 0, px(-8));

    lv_obj_t *unit = make_label(page, &lv_font_montserrat_20, kQuiet, "km/h");
    lv_obj_set_style_text_letter_space(unit, px(2), 0);
    lv_obj_align(unit, LV_ALIGN_CENTER, 0, px(38));

    ui.speed_trip_pill = lv_obj_create(page);
    lv_obj_set_size(ui.speed_trip_pill, px(174), px(28));
    lv_obj_align(ui.speed_trip_pill, LV_ALIGN_CENTER, 0, px(86));
    lv_obj_set_style_radius(ui.speed_trip_pill, px(14), 0);
    lv_obj_set_style_bg_color(ui.speed_trip_pill, kDarkCard, 0);
    lv_obj_set_style_bg_opa(ui.speed_trip_pill, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(ui.speed_trip_pill, kGraphite, 0);
    lv_obj_set_style_border_width(ui.speed_trip_pill, px(1), 0);
    lv_obj_set_style_pad_all(ui.speed_trip_pill, 0, 0);
    lv_obj_clear_flag(ui.speed_trip_pill, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(ui.speed_trip_pill, LV_OBJ_FLAG_SCROLLABLE);

    ui.speed_trip_label = make_label(ui.speed_trip_pill, &lv_font_montserrat_16,
                                     kQuiet, "SIN CONEXION");
    lv_obj_center(ui.speed_trip_label);
}

void disarm_power_confirm() {
    ui.device_power_confirm_armed = false;
    if(ui.device_power_confirm_timer != nullptr) {
        lv_timer_pause(ui.device_power_confirm_timer);
    }
    if(ui.device_power_btn != nullptr && ui.device_power_lbl != nullptr) {
        lv_obj_set_style_bg_color(ui.device_power_btn, kDarkRedCard, 0);
        lv_obj_set_style_bg_color(ui.device_power_btn, kDarkRedCard, LV_STATE_PRESSED);
        lv_label_set_text(ui.device_power_lbl, "APAGAR");
        lv_obj_set_style_text_color(ui.device_power_lbl, kRed, 0);
    }
}

void power_confirm_timeout(lv_timer_t *) {
    disarm_power_confirm();
}

void device_button_event(lv_event_t *event) {
    const auto command = static_cast<moto_device_command_t>(
        reinterpret_cast<std::intptr_t>(lv_event_get_user_data(event)));
    if(command == MOTO_DEVICE_CMD_POWER_OFF) {
        if(!ui.device_power_confirm_armed) {
            ui.device_power_confirm_armed = true;
            lv_obj_set_style_bg_color(ui.device_power_btn, kRed, 0);
            lv_obj_set_style_bg_color(ui.device_power_btn, kRed, LV_STATE_PRESSED);
            lv_label_set_text(ui.device_power_lbl, "CONFIRMA");
            lv_obj_set_style_text_color(ui.device_power_lbl, kBlack, 0);
            if(ui.device_power_confirm_timer != nullptr) {
                lv_timer_set_period(ui.device_power_confirm_timer,
                                    kPowerConfirmTimeoutMs);
                lv_timer_reset(ui.device_power_confirm_timer);
                lv_timer_resume(ui.device_power_confirm_timer);
            }
            return;
        }
        disarm_power_confirm();
    } else {
        disarm_power_confirm();
    }
    if(ui.device_callback != nullptr) {
        ui.device_callback(command, ui.device_callback_context);
    }
}

void configure_flat_btn(lv_obj_t *btn, lv_color_t bg) {
    lv_obj_set_style_bg_color(btn, bg, 0);
    lv_obj_set_style_bg_opa(btn, LV_OPA_COVER, 0);
    lv_obj_set_style_shadow_width(btn, 0, 0);
    lv_obj_set_style_border_width(btn, 0, 0);
    lv_obj_set_style_pad_all(btn, 0, 0);
    lv_obj_set_style_bg_color(btn, bg, LV_STATE_PRESSED);
    lv_obj_set_style_bg_opa(btn, LV_OPA_COVER, LV_STATE_PRESSED);
    lv_obj_set_style_shadow_width(btn, 0, LV_STATE_PRESSED);
    lv_obj_set_style_border_width(btn, 0, LV_STATE_PRESSED);
    lv_obj_set_style_recolor_opa(btn, LV_OPA_TRANSP, LV_STATE_PRESSED);
    lv_obj_set_style_transform_width(btn, 0, LV_STATE_PRESSED);
    lv_obj_set_style_transform_height(btn, 0, LV_STATE_PRESSED);
    lv_obj_add_flag(btn, LV_OBJ_FLAG_GESTURE_BUBBLE);
}

lv_obj_t *make_device_card(lv_obj_t *parent, int width, int height, int y) {
    lv_obj_t *card = lv_obj_create(parent);
    lv_obj_set_size(card, px(width), px(height));
    lv_obj_align(card, LV_ALIGN_TOP_MID, 0, px(y));
    lv_obj_set_style_radius(card, px(16), 0);
    lv_obj_set_style_bg_color(card, kDarkCard, 0);
    lv_obj_set_style_bg_opa(card, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(card, kGraphite, 0);
    lv_obj_set_style_border_width(card, px(1), 0);
    lv_obj_set_style_pad_all(card, 0, 0);
    lv_obj_clear_flag(card, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(card, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_add_flag(card, LV_OBJ_FLAG_GESTURE_BUBBLE);
    return card;
}

void create_device_page() {
    lv_obj_t *page = ui.pages[MOTO_UI_PAGE_DEVICE];

    // Outer circular battery gauge around the top 250 degrees of the bezel.
    ui.device_bat_arc = lv_arc_create(page);
    lv_obj_set_size(ui.device_bat_arc, px(348), px(348));
    lv_obj_center(ui.device_bat_arc);
    lv_arc_set_rotation(ui.device_bat_arc, 145);
    lv_arc_set_bg_angles(ui.device_bat_arc, 0, 250);
    lv_arc_set_range(ui.device_bat_arc, 0, 100);
    lv_arc_set_value(ui.device_bat_arc, 100);
    lv_obj_remove_style(ui.device_bat_arc, nullptr, LV_PART_KNOB);
    lv_obj_clear_flag(ui.device_bat_arc, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_set_style_arc_width(ui.device_bat_arc, px(4), LV_PART_MAIN);
    lv_obj_set_style_arc_color(ui.device_bat_arc, kDarkCard, LV_PART_MAIN);
    lv_obj_set_style_arc_width(ui.device_bat_arc, px(4), LV_PART_INDICATOR);
    lv_obj_set_style_arc_color(ui.device_bat_arc, kIce, LV_PART_INDICATOR);

    ui.device_title = make_label(page, &lv_font_montserrat_16, kQuiet, "SISTEMA");
    lv_obj_set_style_text_letter_space(ui.device_title, px(3), 0);
    lv_obj_align(ui.device_title, LV_ALIGN_TOP_MID, 0, px(24));

    // BLE status pill
    ui.device_ble_pill = lv_obj_create(page);
    lv_obj_set_size(ui.device_ble_pill, px(164), px(23));
    lv_obj_align(ui.device_ble_pill, LV_ALIGN_TOP_MID, 0, px(46));
    lv_obj_set_style_radius(ui.device_ble_pill, px(12), 0);
    lv_obj_set_style_bg_color(ui.device_ble_pill, kDarkCard, 0);
    lv_obj_set_style_bg_opa(ui.device_ble_pill, LV_OPA_COVER, 0);
    lv_obj_set_style_border_color(ui.device_ble_pill, kGraphite, 0);
    lv_obj_set_style_border_width(ui.device_ble_pill, px(1), 0);
    lv_obj_set_style_pad_all(ui.device_ble_pill, 0, 0);
    lv_obj_clear_flag(ui.device_ble_pill, LV_OBJ_FLAG_CLICKABLE);
    lv_obj_clear_flag(ui.device_ble_pill, LV_OBJ_FLAG_SCROLLABLE);

    ui.device_ble_dot = lv_obj_create(ui.device_ble_pill);
    lv_obj_remove_style_all(ui.device_ble_dot);
    lv_obj_set_size(ui.device_ble_dot, px(7), px(7));
    lv_obj_align(ui.device_ble_dot, LV_ALIGN_LEFT_MID, px(12), 0);
    lv_obj_set_style_radius(ui.device_ble_dot, LV_RADIUS_CIRCLE, 0);
    lv_obj_set_style_bg_color(ui.device_ble_dot, kQuiet, 0);
    lv_obj_set_style_bg_opa(ui.device_ble_dot, LV_OPA_COVER, 0);
    lv_obj_clear_flag(ui.device_ble_dot, LV_OBJ_FLAG_CLICKABLE);

    ui.device_ble_val = make_label(ui.device_ble_pill, &lv_font_montserrat_16,
                                   kQuiet, "BLE ESPERANDO");
    lv_obj_align(ui.device_ble_val, LV_ALIGN_LEFT_MID, px(24), 0);

    // Card 1: Battery
    lv_obj_t *bat_card = make_device_card(page, 244, 58, 76);
    lv_obj_t *bat_kicker = make_label(bat_card, &lv_font_montserrat_16,
                                      kQuiet, "BATERIA");
    lv_obj_set_pos(bat_kicker, px(14), px(6));

    ui.device_battery_val = make_label(bat_card, &lv_font_montserrat_28,
                                       kIce, "USB");
    lv_obj_set_pos(ui.device_battery_val, px(14), px(25));

    ui.device_battery_sub = make_label(bat_card, &lv_font_montserrat_16,
                                       kSoft, "Solo USB");
    lv_obj_set_pos(ui.device_battery_sub, px(118), px(9));

    ui.device_battery_volt = make_label(bat_card, &lv_font_montserrat_16,
                                        kQuiet, "Cable USB");
    lv_obj_set_pos(ui.device_battery_volt, px(118), px(31));

    // Card 2: Brightness with 4 step bars and - / + controls
    lv_obj_t *bright_card = make_device_card(page, 252, 72, 142);
    lv_obj_t *bright_kicker = make_label(bright_card, &lv_font_montserrat_16,
                                         kQuiet, "BRILLO");
    lv_obj_set_pos(bright_kicker, px(14), px(7));

    ui.device_bright_val = make_label(bright_card, &lv_font_montserrat_28,
                                      kWhite, "100%");
    lv_obj_set_pos(ui.device_bright_val, px(14), px(25));

    for(int i = 0; i < 4; ++i) {
        ui.device_bright_bars[i] = lv_obj_create(bright_card);
        lv_obj_remove_style_all(ui.device_bright_bars[i]);
        lv_obj_set_size(ui.device_bright_bars[i], px(16), px(5));
        lv_obj_set_pos(ui.device_bright_bars[i], px(14 + i * 20), px(58));
        lv_obj_set_style_radius(ui.device_bright_bars[i], px(2), 0);
        lv_obj_set_style_bg_color(ui.device_bright_bars[i], kBaringOrange, 0);
        lv_obj_set_style_bg_opa(ui.device_bright_bars[i], LV_OPA_COVER, 0);
        lv_obj_clear_flag(ui.device_bright_bars[i], LV_OBJ_FLAG_CLICKABLE);
    }

    ui.device_bright_minus_btn = lv_button_create(bright_card);
    lv_obj_set_size(ui.device_bright_minus_btn, px(44), px(42));
    lv_obj_set_pos(ui.device_bright_minus_btn, px(144), px(15));
    lv_obj_set_style_radius(ui.device_bright_minus_btn, px(12), 0);
    lv_obj_set_style_radius(ui.device_bright_minus_btn, px(12), LV_STATE_PRESSED);
    configure_flat_btn(ui.device_bright_minus_btn, kGraphite);
    lv_obj_add_event_cb(
        ui.device_bright_minus_btn, device_button_event, LV_EVENT_CLICKED,
        reinterpret_cast<void *>(static_cast<std::intptr_t>(
            MOTO_DEVICE_CMD_BRIGHTNESS_DOWN)));
    lv_obj_t *minus_lbl = make_label(ui.device_bright_minus_btn,
                                     &lv_font_montserrat_20, kWhite, "-");
    lv_obj_center(minus_lbl);

    ui.device_bright_plus_btn = lv_button_create(bright_card);
    lv_obj_set_size(ui.device_bright_plus_btn, px(44), px(42));
    lv_obj_set_pos(ui.device_bright_plus_btn, px(196), px(15));
    lv_obj_set_style_radius(ui.device_bright_plus_btn, px(12), 0);
    lv_obj_set_style_radius(ui.device_bright_plus_btn, px(12), LV_STATE_PRESSED);
    configure_flat_btn(ui.device_bright_plus_btn, kBaringOrange);
    lv_obj_add_event_cb(
        ui.device_bright_plus_btn, device_button_event, LV_EVENT_CLICKED,
        reinterpret_cast<void *>(static_cast<std::intptr_t>(
            MOTO_DEVICE_CMD_BRIGHTNESS_UP)));
    lv_obj_t *plus_lbl = make_label(ui.device_bright_plus_btn,
                                    &lv_font_montserrat_20, kBlack, "+");
    lv_obj_center(plus_lbl);

    // Bottom actions: Demo Ride toggle & Power Off (with 2-tap confirm)
    ui.device_demo_btn = lv_button_create(page);
    lv_obj_set_size(ui.device_demo_btn, px(114), px(38));
    lv_obj_set_pos(ui.device_demo_btn, px(60), px(224));
    lv_obj_set_style_radius(ui.device_demo_btn, px(19), 0);
    lv_obj_set_style_radius(ui.device_demo_btn, px(19), LV_STATE_PRESSED);
    configure_flat_btn(ui.device_demo_btn, kDarkCard);
    lv_obj_set_style_border_color(ui.device_demo_btn, kIce, 0);
    lv_obj_set_style_border_width(ui.device_demo_btn, px(1), 0);
    lv_obj_set_style_border_color(ui.device_demo_btn, kIce, LV_STATE_PRESSED);
    lv_obj_set_style_border_width(ui.device_demo_btn, px(1), LV_STATE_PRESSED);
    lv_obj_add_event_cb(
        ui.device_demo_btn, device_button_event, LV_EVENT_CLICKED,
        reinterpret_cast<void *>(static_cast<std::intptr_t>(
            MOTO_DEVICE_CMD_TOGGLE_DEMO)));
    ui.device_demo_lbl = make_label(ui.device_demo_btn,
                                    &lv_font_montserrat_16, kIce, "DEMO OFF");
    lv_obj_center(ui.device_demo_lbl);

    ui.device_power_btn = lv_button_create(page);
    lv_obj_set_size(ui.device_power_btn, px(114), px(38));
    lv_obj_set_pos(ui.device_power_btn, px(186), px(224));
    lv_obj_set_style_radius(ui.device_power_btn, px(19), 0);
    lv_obj_set_style_radius(ui.device_power_btn, px(19), LV_STATE_PRESSED);
    configure_flat_btn(ui.device_power_btn, kDarkRedCard);
    lv_obj_set_style_border_color(ui.device_power_btn, kRed, 0);
    lv_obj_set_style_border_width(ui.device_power_btn, px(1), 0);
    lv_obj_set_style_border_color(ui.device_power_btn, kRed, LV_STATE_PRESSED);
    lv_obj_set_style_border_width(ui.device_power_btn, px(1), LV_STATE_PRESSED);
    lv_obj_add_event_cb(
        ui.device_power_btn, device_button_event, LV_EVENT_CLICKED,
        reinterpret_cast<void *>(static_cast<std::intptr_t>(
            MOTO_DEVICE_CMD_POWER_OFF)));
    ui.device_power_lbl = make_label(ui.device_power_btn,
                                     &lv_font_montserrat_16, kRed, "APAGAR");
    lv_obj_center(ui.device_power_lbl);

    ui.device_power_confirm_timer = lv_timer_create(
        power_confirm_timeout, kPowerConfirmTimeoutMs, nullptr);
    lv_timer_pause(ui.device_power_confirm_timer);

    ui.device_diag_val = make_label(page, &lv_font_montserrat_16, kQuiet,
                                    "ESP32-S3 | RAM 185 KB");
    lv_obj_set_width(ui.device_diag_val, px(240));
    lv_obj_set_style_text_align(ui.device_diag_val, LV_TEXT_ALIGN_CENTER, 0);
    lv_obj_align(ui.device_diag_val, LV_ALIGN_TOP_MID, 0, px(278));

    ui.device.brightness_percent = 100;
    ui.device.battery_percent = 0;
    ui.device.battery_present = 0;
    ui.device.free_heap_kb = 185;
    update_device_view();
}

void update_device_view() {
    if(ui.pages[MOTO_UI_PAGE_DEVICE] == nullptr) return;

    char bat_val_str[16];
    char bat_sub_str[28];
    char bat_volt_str[28];
    lv_color_t arc_color = kIce;
    uint8_t arc_pct = 100;
    if(ui.device.battery_present) {
        uint8_t pct = ui.device.battery_percent;
        if((pct == 0 || pct > 100) && ui.device.battery_voltage_mv >= 3300) {
            pct = static_cast<uint8_t>(std::clamp(
                (ui.device.battery_voltage_mv - 3300) * 100 / 900, 0, 100));
        }
        arc_pct = pct;
        std::snprintf(bat_val_str, sizeof(bat_val_str), "%u%%", pct);
        std::snprintf(bat_volt_str, sizeof(bat_volt_str), "%.2f V  Li-Po",
                      ui.device.battery_voltage_mv / 1000.0f);
        if(ui.device.battery_charging) {
            std::snprintf(bat_sub_str, sizeof(bat_sub_str), "Cargando");
            arc_color = kIce;
            lv_obj_set_style_text_color(ui.device_battery_val, kIce, 0);
            lv_obj_set_style_text_color(ui.device_battery_sub, kIce, 0);
        } else {
            std::snprintf(bat_sub_str, sizeof(bat_sub_str), "En uso");
            arc_color = pct > 20 ? kGreen : (pct > 10 ? kAmber : kRed);
            lv_obj_set_style_text_color(ui.device_battery_val, arc_color, 0);
            lv_obj_set_style_text_color(ui.device_battery_sub, kSoft, 0);
        }
    } else {
        std::snprintf(bat_val_str, sizeof(bat_val_str), "USB");
        std::snprintf(bat_sub_str, sizeof(bat_sub_str), "Solo USB");
        std::snprintf(bat_volt_str, sizeof(bat_volt_str), "Cable conectado");
        arc_color = kIce;
        lv_obj_set_style_text_color(ui.device_battery_val, kIce, 0);
        lv_obj_set_style_text_color(ui.device_battery_sub, kSoft, 0);
    }
    lv_arc_set_value(ui.device_bat_arc, arc_pct);
    lv_obj_set_style_arc_color(ui.device_bat_arc, arc_color, LV_PART_INDICATOR);
    lv_label_set_text(ui.device_battery_val, bat_val_str);
    lv_label_set_text(ui.device_battery_sub, bat_sub_str);
    lv_label_set_text(ui.device_battery_volt, bat_volt_str);

    const uint8_t bright = std::min<uint8_t>(ui.device.brightness_percent, 100);
    char bright_str[16];
    std::snprintf(bright_str, sizeof(bright_str), "%u%%", bright);
    lv_label_set_text(ui.device_bright_val, bright_str);
    const int lit_bars = bright >= 90 ? 4 : (bright >= 65 ? 3 : (bright >= 35 ? 2 : 1));
    for(int i = 0; i < 4; ++i) {
        lv_obj_set_style_bg_color(ui.device_bright_bars[i],
                                  i < lit_bars ? kBaringOrange : kGraphite, 0);
    }

    const bool ble_on = ui.device.ble_connected != 0 ||
                        ui.phone_connection == MOTO_UI_PHONE_ONLINE;
    if(ble_on) {
        lv_label_set_text(ui.device_ble_val, "BLE CONECTADO");
        lv_obj_set_style_text_color(ui.device_ble_val, kGreen, 0);
        lv_obj_set_style_bg_color(ui.device_ble_dot, kGreen, 0);
        lv_obj_set_style_bg_color(ui.device_ble_pill, kDarkGreenCard, 0);
        lv_obj_set_style_border_color(ui.device_ble_pill, kGreen, 0);
    } else {
        lv_label_set_text(ui.device_ble_val, "BLE ESPERANDO");
        lv_obj_set_style_text_color(ui.device_ble_val, kQuiet, 0);
        lv_obj_set_style_bg_color(ui.device_ble_dot, kQuiet, 0);
        lv_obj_set_style_bg_color(ui.device_ble_pill, kDarkCard, 0);
        lv_obj_set_style_border_color(ui.device_ble_pill, kGraphite, 0);
    }

    const bool demo_on = ui.demo_active || ui.device.demo_active != 0;
    if(demo_on) {
        lv_label_set_text(ui.device_demo_lbl, "DEMO ON");
        lv_obj_set_style_text_color(ui.device_demo_lbl, kBlack, 0);
        lv_obj_set_style_bg_color(ui.device_demo_btn, kIce, 0);
        lv_obj_set_style_bg_color(ui.device_demo_btn, kIce, LV_STATE_PRESSED);
    } else {
        lv_label_set_text(ui.device_demo_lbl, "DEMO OFF");
        lv_obj_set_style_text_color(ui.device_demo_lbl, kIce, 0);
        lv_obj_set_style_bg_color(ui.device_demo_btn, kDarkCard, 0);
        lv_obj_set_style_bg_color(ui.device_demo_btn, kDarkCard, LV_STATE_PRESSED);
    }

    char diag_str[48];
    std::snprintf(diag_str, sizeof(diag_str), "ESP32-S3 | RAM %lu KB",
                  static_cast<unsigned long>(ui.device.free_heap_kb));
    lv_label_set_text(ui.device_diag_val, diag_str);
}

void set_boot_content_opacity(void *object, int32_t opacity) {
    lv_obj_set_style_opa(static_cast<lv_obj_t *>(object), opacity, 0);
}

}  // namespace

extern "C" void moto_nav_ui_show_boot_screen(void) {
    /* This entry point is also used while the full UI is live. Delete every
       timer that retains widget pointers before reset_ui_state() and
       lv_obj_clean() invalidate the tree. */
    if(ui.page_dots_timer != nullptr) {
        lv_timer_delete(ui.page_dots_timer);
        ui.page_dots_timer = nullptr;
    }
    if(ui.nav_route_motion_timer != nullptr) {
        lv_timer_delete(ui.nav_route_motion_timer);
        ui.nav_route_motion_timer = nullptr;
    }
    if(ui.nav_lifecycle_timer != nullptr) {
        lv_timer_delete(ui.nav_lifecycle_timer);
        ui.nav_lifecycle_timer = nullptr;
    }
    if(ui.nav_success_timer != nullptr) {
        lv_timer_delete(ui.nav_success_timer);
        ui.nav_success_timer = nullptr;
    }
    if(ui.device_power_confirm_timer != nullptr) {
        lv_timer_delete(ui.device_power_confirm_timer);
        ui.device_power_confirm_timer = nullptr;
    }
    reset_ui_state();
    ui.screen = lv_screen_active();
    lv_obj_clean(ui.screen);
    lv_obj_remove_flag(ui.screen, LV_OBJ_FLAG_SCROLLABLE);
    const lv_color_t boot_black = LV_COLOR_MAKE(0x00, 0x00, 0x00);
    const lv_color_t boot_white = LV_COLOR_MAKE(0xFF, 0xFF, 0xFF);
    lv_obj_set_style_bg_color(ui.screen, boot_black, 0);
    lv_obj_set_style_bg_opa(ui.screen, LV_OPA_COVER, 0);

    // Keep the AMOLED background truly black and animate only the white mark.
    // A single opacity animation with a delayed reverse is cheaper than
    // per-letter animation and fits inside the existing 1.25 s boot cadence.
    lv_obj_t *content = make_layer(ui.screen);
    lv_obj_set_style_opa(content, LV_OPA_TRANSP, 0);

    lv_obj_t *moto = make_label(content, &lv_font_montserrat_48,
                                boot_white, "MOTO");
    lv_obj_set_style_text_letter_space(moto, px(4), 0);
    lv_obj_set_style_text_outline_stroke_color(moto, boot_white, 0);
    lv_obj_set_style_text_outline_stroke_width(moto, px(2), 0);
    lv_obj_set_style_text_outline_stroke_opa(moto, LV_OPA_COVER, 0);
    lv_obj_set_style_transform_scale_x(moto, 340, 0);
    lv_obj_set_style_transform_scale_y(moto, 340, 0);
    lv_obj_align(moto, LV_ALIGN_CENTER, 0, px(-37));

    lv_obj_t *gps = make_label(content, &lv_font_montserrat_48,
                               boot_white, "GPS");
    lv_obj_set_style_text_letter_space(gps, px(10), 0);
    lv_obj_set_style_text_outline_stroke_color(gps, boot_white, 0);
    lv_obj_set_style_text_outline_stroke_width(gps, px(2), 0);
    lv_obj_set_style_text_outline_stroke_opa(gps, LV_OPA_COVER, 0);
    lv_obj_set_style_transform_scale_x(gps, 340, 0);
    lv_obj_set_style_transform_scale_y(gps, 340, 0);
    lv_obj_align(gps, LV_ALIGN_CENTER, 0, px(35));

    // One deliberate signature: a road-like diagonal cut through two solid
    // white velocity bars. No grey, colour or decorative loading spinner.
    for(int i = 0; i < 2; ++i) {
        lv_obj_t *bar = lv_obj_create(content);
        lv_obj_remove_style_all(bar);
        lv_obj_set_size(bar, px(i == 0 ? 56 : 38), px(5));
        lv_obj_set_pos(bar, px(i == 0 ? 73 : 250), px(i == 0 ? 259 : 94));
        lv_obj_set_style_bg_color(bar, boot_white, 0);
        lv_obj_set_style_bg_opa(bar, LV_OPA_COVER, 0);
        lv_obj_set_style_transform_rotation(bar, -120, 0);
    }

    lv_anim_t fade;
    lv_anim_init(&fade);
    lv_anim_set_var(&fade, content);
    lv_anim_set_exec_cb(&fade, set_boot_content_opacity);
    lv_anim_set_values(&fade, LV_OPA_TRANSP, LV_OPA_COVER);
    lv_anim_set_delay(&fade, 30);
    lv_anim_set_duration(&fade, 230);
    lv_anim_set_reverse_delay(&fade, 650);
    lv_anim_set_reverse_duration(&fade, 260);
    lv_anim_set_path_cb(&fade, lv_anim_path_ease_in_out);
    lv_anim_start(&fade);
}

extern "C" void moto_nav_ui_show_power_off_screen(void) {
    if(ui.screen == nullptr) return;
    if(ui.page_dots_timer != nullptr) {
        lv_timer_delete(ui.page_dots_timer);
        ui.page_dots_timer = nullptr;
    }
    if(ui.nav_route_motion_timer != nullptr) {
        lv_timer_delete(ui.nav_route_motion_timer);
        ui.nav_route_motion_timer = nullptr;
    }
    if(ui.nav_lifecycle_timer != nullptr) {
        lv_timer_delete(ui.nav_lifecycle_timer);
        ui.nav_lifecycle_timer = nullptr;
    }
    if(ui.nav_success_timer != nullptr) {
        lv_timer_delete(ui.nav_success_timer);
        ui.nav_success_timer = nullptr;
    }
    if(ui.device_power_confirm_timer != nullptr) {
        lv_timer_delete(ui.device_power_confirm_timer);
        ui.device_power_confirm_timer = nullptr;
    }
    ui.device_power_confirm_armed = false;

    lv_obj_clean(ui.screen);
    lv_obj_set_style_bg_color(ui.screen, LV_COLOR_MAKE(0x00, 0x00, 0x00), 0);
    lv_obj_set_style_bg_opa(ui.screen, LV_OPA_COVER, 0);

    lv_obj_t *brand = make_label(ui.screen, &lv_font_montserrat_48,
                                 LV_COLOR_MAKE(0xFF, 0xFF, 0xFF), "MOTO");
    lv_obj_set_style_text_letter_space(brand, px(4), 0);
    lv_obj_set_style_text_outline_stroke_color(
        brand, LV_COLOR_MAKE(0xFF, 0xFF, 0xFF), 0);
    lv_obj_set_style_text_outline_stroke_width(brand, px(2), 0);
    lv_obj_set_style_text_outline_stroke_opa(brand, LV_OPA_COVER, 0);
    lv_obj_align(brand, LV_ALIGN_CENTER, 0, px(-18));

    lv_obj_t *status = make_label(ui.screen, &lv_font_montserrat_16,
                                  LV_COLOR_MAKE(0xFF, 0xFF, 0xFF),
                                  "APAGANDO");
    lv_obj_set_style_text_letter_space(status, px(4), 0);
    lv_obj_align(status, LV_ALIGN_CENTER, 0, px(35));
}

extern "C" void moto_nav_ui_create(void) {
    reset_ui_state();
    ui.screen = lv_screen_active();
    lv_obj_clean(ui.screen);
    lv_obj_remove_flag(ui.screen, LV_OBJ_FLAG_SCROLLABLE);
    lv_obj_set_style_bg_color(ui.screen, kBlack, 0);
    lv_obj_set_style_bg_opa(ui.screen, LV_OPA_COVER, 0);
    lv_obj_add_event_cb(ui.screen, gesture_event, LV_EVENT_GESTURE, nullptr);
    for(int i = 0; i < MOTO_UI_PAGE_COUNT; ++i) {
        ui.pages[i] = make_layer(ui.screen);
        lv_obj_add_flag(ui.pages[i], LV_OBJ_FLAG_GESTURE_BUBBLE);
    }
    create_navigation_page();
    create_speed_page();
    create_device_page();
    create_page_dots();
    // Press events are delivered to the topmost object under the finger, not
    // necessarily to its page. Register once across the finished tree so any
    // touch reliably wakes the dots, including the map and system controls.
    install_interaction_wake(ui.screen);

    moto_ui_state_t initial{};
    initial.mode = MOTO_UI_ACQUIRING_FIX;
    initial.page = MOTO_UI_PAGE_NAVIGATION;
    initial.maneuver = MOTO_MANEUVER_STRAIGHT;
    initial.traffic = MOTO_TRAFFIC_UNKNOWN;
    moto_nav_ui_set_state(&initial);
    show_page(MOTO_UI_PAGE_NAVIGATION, true);
}

extern "C" void moto_nav_ui_set_state(const moto_ui_state_t *state) {
    if(state == nullptr || ui.screen == nullptr) return;
    if(ui.page != MOTO_UI_PAGE_DEVICE || state->page == MOTO_UI_PAGE_DEVICE) {
        show_page(state->page);
    }
    // Hidden pages do not need to be invalidated. Page changes immediately
    // apply a fresh snapshot through PhoneNavBridge, so this keeps every page
    // correct while avoiding extra redraws per navigation update.
    switch(ui.page) {
        case MOTO_UI_PAGE_NAVIGATION: update_navigation(state); break;
        case MOTO_UI_PAGE_SPEED: update_speedometer(state); break;
        case MOTO_UI_PAGE_DEVICE:
        case MOTO_UI_PAGE_COUNT: break;
    }
}

extern "C" void moto_nav_ui_set_motion_state(const moto_ui_state_t *state) {
    if(state == nullptr || ui.screen == nullptr || state->page != ui.page) return;
    // QMI8658 samples arrive at high frequency. Only the route polyline
    // actually changes with yaw; labels, arcs and hidden pages remain
    // untouched so LVGL submits a small, bounded dirty region.
    if(ui.page == MOTO_UI_PAGE_NAVIGATION) {
        update_building_geometry(state);
        update_road_geometry(state);
        update_route_geometry(state);
    }
}

extern "C" void moto_nav_ui_set_phone_connection(
    moto_ui_phone_connection_t connection) {
    if(ui.screen == nullptr || connection < MOTO_UI_PHONE_OFFLINE ||
       connection > MOTO_UI_PHONE_ONLINE) {
        return;
    }
    if(ui.phone_connection == connection) return;
    const bool became_online =
        connection == MOTO_UI_PHONE_ONLINE &&
        ui.phone_connection != MOTO_UI_PHONE_ONLINE;
    ui.phone_connection = connection;
    if(became_online) {
        ui.lifecycle_success_active = true;
        if(ui.nav_success_timer != nullptr) {
            lv_timer_set_period(ui.nav_success_timer,
                                kConnectionSuccessHoldMs);
            lv_timer_reset(ui.nav_success_timer);
            lv_timer_resume(ui.nav_success_timer);
        }
    } else if(connection != MOTO_UI_PHONE_ONLINE) {
        ui.lifecycle_success_active = false;
        if(ui.nav_success_timer != nullptr) {
            lv_timer_pause(ui.nav_success_timer);
        }
    }
    refresh_lifecycle();
    update_device_view();
}

extern "C" void moto_nav_ui_set_reduce_motion(uint8_t reduce_motion) {
    ui.reduce_motion = reduce_motion != 0;
    if(ui.nav_lifecycle_timer != nullptr) {
        if(ui.reduce_motion) {
            lv_timer_pause(ui.nav_lifecycle_timer);
        } else {
            lv_timer_resume(ui.nav_lifecycle_timer);
        }
    }
    refresh_lifecycle();
}

extern "C" void moto_nav_ui_set_page(moto_ui_page_t page) {
    if(ui.screen != nullptr) show_page(page, true);
}

extern "C" moto_ui_page_t moto_nav_ui_get_page(void) {
    return ui.page;
}

extern "C" void moto_nav_ui_set_page_change_callback(
    moto_page_change_callback_t callback, void *context) {
    ui.page_callback = callback;
    ui.page_callback_context = context;
}

extern "C" void moto_nav_ui_set_demo_active(uint8_t enabled) {
    ui.demo_active = enabled != 0;
    refresh_lifecycle();
    update_device_view();
}

extern "C" void moto_nav_ui_set_demo_change_callback(
    moto_demo_change_callback_t callback, void *context) {
    ui.demo_callback = callback;
    ui.demo_callback_context = context;
}

extern "C" void moto_nav_ui_set_device_state(const moto_device_state_t *state) {
    if(state == nullptr) return;
    ui.device = *state;
    if(ui.page == MOTO_UI_PAGE_DEVICE) {
        update_device_view();
    }
}

extern "C" void moto_nav_ui_set_device_command_callback(
    moto_device_command_callback_t callback, void *context) {
    ui.device_callback = callback;
    ui.device_callback_context = context;
}
