#include "board_port.h"
#include "phone_nav_bridge_test_probe.hpp"

#include <algorithm>
#include <chrono>
#include <cstdint>
#include <mutex>
#include <string>

namespace {

std::recursive_mutex board_mutex;
std::mutex probe_mutex;
moto_page_change_callback_t page_callback = nullptr;
void* page_callback_context = nullptr;
moto_device_command_callback_t device_callback = nullptr;
void* device_callback_context = nullptr;
moto_demo_change_callback_t demo_callback = nullptr;
void* demo_callback_context = nullptr;
int apply_count = 0;
int board_lock_count = 0;
bool board_lock_available = true;
std::string last_road_name;
uint16_t last_heading_deg = 0;
uint8_t last_route_point_count = 0;
uint8_t last_road_point_count = 0;
uint8_t last_road_polyline_count = 0;
uint8_t last_road_class = 0;
uint8_t last_building_point_count = 0;
uint8_t last_building_footprint_count = 0;
uint8_t last_building_class = 0;
uint8_t last_demo_active = 0;
moto_maneuver_t last_maneuver = MOTO_MANEUVER_STRAIGHT;
uint32_t last_distance_to_maneuver_m = 0;
moto_ui_phone_connection_t last_phone_connection = MOTO_UI_PHONE_OFFLINE;
moto_ui_page_t current_page = MOTO_UI_PAGE_NAVIGATION;
moto_device_state_t last_device_state{};

constexpr uint8_t kStubBrightnessSteps[] = {100, 75, 45, 15};
uint8_t stub_brightness_index = 0;

}  // namespace

extern "C" int64_t esp_timer_get_time(void) {
  const auto elapsed = std::chrono::steady_clock::now().time_since_epoch();
  return std::chrono::duration_cast<std::chrono::microseconds>(elapsed).count();
}

extern "C" esp_err_t board_port_init(void) { return ESP_OK; }
extern "C" lv_display_t* board_port_get_display(void) { return nullptr; }

extern "C" bool board_port_lock(uint32_t) {
  {
    const std::lock_guard<std::mutex> lock(probe_mutex);
    ++board_lock_count;
    if (!board_lock_available) return false;
  }
  board_mutex.lock();
  return true;
}

extern "C" void board_port_unlock(void) { board_mutex.unlock(); }

extern "C" esp_err_t board_port_set_brightness(uint8_t) { return ESP_OK; }

extern "C" uint8_t board_port_cycle_brightness(void) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  stub_brightness_index = (stub_brightness_index + 1U) % 4U;
  return kStubBrightnessSteps[stub_brightness_index];
}

extern "C" uint8_t board_port_step_brightness(int8_t delta) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  if (delta > 0 && stub_brightness_index > 0) {
    --stub_brightness_index;
  } else if (delta < 0 && stub_brightness_index < 3) {
    ++stub_brightness_index;
  }
  return kStubBrightnessSteps[stub_brightness_index];
}

extern "C" uint8_t board_port_get_brightness(void) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return kStubBrightnessSteps[stub_brightness_index];
}

extern "C" esp_err_t board_port_get_battery_status(
    board_battery_status_t* status) {
  if (status == nullptr) return ESP_FAIL;
  status->percent = 84;
  status->is_charging = true;
  status->is_connected = true;
  status->voltage_mv = 4'120;
  return ESP_OK;
}

extern "C" void moto_nav_ui_create(void) {}
extern "C" void moto_nav_ui_show_boot_screen(void) {}
extern "C" void moto_nav_ui_show_power_off_screen(void) {}

extern "C" void moto_nav_ui_set_state(const moto_ui_state_t* state) {
  if (state == nullptr) {
    return;
  }
  const std::lock_guard<std::mutex> lock(probe_mutex);
  ++apply_count;
  if (current_page != MOTO_UI_PAGE_DEVICE || state->page == MOTO_UI_PAGE_DEVICE) {
    current_page = state->page;
  }
  last_road_name = state->next_road_name == nullptr
                       ? ""
                       : state->next_road_name;
  last_heading_deg = state->heading_deg;
  last_route_point_count = state->route_point_count;
  last_road_point_count = state->road_point_count;
  last_road_polyline_count = state->road_polyline_count;
  last_road_class = state->road_polyline_count == 0
                        ? 0
                        : state->road_polylines[0].road_class;
  last_building_point_count = state->building_point_count;
  last_building_footprint_count = state->building_footprint_count;
  last_building_class = state->building_footprint_count == 0
                            ? 0
                            : state->building_footprints[0].building_class;
  last_maneuver = state->maneuver;
  last_distance_to_maneuver_m = state->distance_to_maneuver_m;
}

extern "C" void moto_nav_ui_set_motion_state(const moto_ui_state_t* state) {
  moto_nav_ui_set_state(state);
}

extern "C" void moto_nav_ui_set_phone_connection(
    moto_ui_phone_connection_t connection) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  last_phone_connection = connection;
}

extern "C" void moto_nav_ui_set_reduce_motion(uint8_t) {}

extern "C" void moto_nav_ui_set_page(moto_ui_page_t page) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  current_page = page;
}

extern "C" moto_ui_page_t moto_nav_ui_get_page(void) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return current_page;
}

extern "C" void moto_nav_ui_set_page_change_callback(
    moto_page_change_callback_t callback,
    void* context) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  page_callback = callback;
  page_callback_context = context;
}

extern "C" void moto_nav_ui_set_device_state(const moto_device_state_t* state) {
  if (state == nullptr) return;
  const std::lock_guard<std::mutex> lock(probe_mutex);
  last_device_state = *state;
}

extern "C" void moto_nav_ui_set_device_command_callback(
    moto_device_command_callback_t callback,
    void* context) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  device_callback = callback;
  device_callback_context = context;
}

extern "C" void moto_nav_ui_set_demo_active(uint8_t enabled) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  last_demo_active = enabled;
}

extern "C" void moto_nav_ui_set_demo_change_callback(
    moto_demo_change_callback_t callback,
    void* context) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  demo_callback = callback;
  demo_callback_context = context;
}

namespace moto::test {

void reset_phone_nav_bridge_probe() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  apply_count = 0;
  board_lock_count = 0;
  board_lock_available = true;
  last_road_name.clear();
  last_heading_deg = 0;
  last_route_point_count = 0;
  last_road_point_count = 0;
  last_road_polyline_count = 0;
  last_road_class = 0;
  last_building_point_count = 0;
  last_building_footprint_count = 0;
  last_building_class = 0;
  last_demo_active = 0;
  last_maneuver = MOTO_MANEUVER_STRAIGHT;
  last_distance_to_maneuver_m = 0;
  last_phone_connection = MOTO_UI_PHONE_OFFLINE;
  current_page = MOTO_UI_PAGE_NAVIGATION;
  last_device_state = {};
  stub_brightness_index = 0;
}

void emit_page_change(moto_ui_page_t page) {
  moto_page_change_callback_t callback = nullptr;
  void* context = nullptr;
  {
    const std::lock_guard<std::mutex> lock(probe_mutex);
    current_page = page;
    callback = page_callback;
    context = page_callback_context;
  }
  if (callback == nullptr) {
    return;
  }

  // LVGL invokes input callbacks while its recursive board lock is held.
  const std::lock_guard<std::recursive_mutex> lock(board_mutex);
  callback(page, context);
}

void emit_device_command(moto_device_command_t command) {
  moto_device_command_callback_t callback = nullptr;
  void* context = nullptr;
  {
    const std::lock_guard<std::mutex> lock(probe_mutex);
    callback = device_callback;
    context = device_callback_context;
  }
  if (callback == nullptr) return;
  const std::lock_guard<std::recursive_mutex> lock(board_mutex);
  callback(command, context);
}

void emit_demo_change(bool enabled) {
  moto_demo_change_callback_t callback = nullptr;
  void* context = nullptr;
  {
    const std::lock_guard<std::mutex> lock(probe_mutex);
    callback = demo_callback;
    context = demo_callback_context;
  }
  if (callback == nullptr) return;
  const std::lock_guard<std::recursive_mutex> lock(board_mutex);
  callback(enabled ? 1U : 0U, context);
}

int phone_nav_bridge_apply_count() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return apply_count;
}

int phone_nav_bridge_board_lock_count() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return board_lock_count;
}

void phone_nav_bridge_set_board_lock_available(bool available) {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  board_lock_available = available;
}

std::string phone_nav_bridge_last_road_name() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_road_name;
}

uint16_t phone_nav_bridge_last_heading_deg() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_heading_deg;
}

uint8_t phone_nav_bridge_last_route_point_count() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_route_point_count;
}

uint8_t phone_nav_bridge_last_road_point_count() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_road_point_count;
}

uint8_t phone_nav_bridge_last_road_polyline_count() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_road_polyline_count;
}

uint8_t phone_nav_bridge_last_road_class() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_road_class;
}

uint8_t phone_nav_bridge_last_building_point_count() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_building_point_count;
}

uint8_t phone_nav_bridge_last_building_footprint_count() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_building_footprint_count;
}

uint8_t phone_nav_bridge_last_building_class() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_building_class;
}

moto_ui_phone_connection_t phone_nav_bridge_last_phone_connection() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_phone_connection;
}

moto_ui_page_t phone_nav_bridge_current_page() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return current_page;
}

moto_device_state_t phone_nav_bridge_last_device_state() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_device_state;
}

uint8_t phone_nav_bridge_board_brightness() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return kStubBrightnessSteps[stub_brightness_index];
}

bool phone_nav_bridge_last_demo_active() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_demo_active != 0;
}

moto_maneuver_t phone_nav_bridge_last_maneuver() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_maneuver;
}

uint32_t phone_nav_bridge_last_distance_to_maneuver_m() {
  const std::lock_guard<std::mutex> lock(probe_mutex);
  return last_distance_to_maneuver_m;
}

}  // namespace moto::test
