// A pretend Bluetooth sound card for PipeWire: three profiles that can be switched, nothing else.
#include <errno.h>
#include <pipewire/impl.h>
#include <pipewire/pipewire.h>
#include <spa/monitor/utils.h>
#include <spa/monitor/device.h>
#include <spa/param/profile.h>
#include <spa/pod/builder.h>
#include <spa/pod/parser.h>

static const struct { const char *name, *description; int priority, sinks; } profiles[] = {
	{ "off", "Off", 0, 0 },
	{ "a2dp-sink-sbc", "High Fidelity Playback (A2DP Sink, codec SBC)", 129, 1 },
	{ "a2dp-sink", "High Fidelity Playback (A2DP Sink, codec AAC)", 130, 1 },
};
#define N_PROFILES 3

static struct {
	struct spa_device device;
	struct spa_hook_list hooks;
	struct spa_param_info params[2];
	int active;
} card = { .active = 1 };

static void emit_info(void)
{
	static const struct spa_dict_item items[] = {
		{ "device.api", "bluez5" },
		{ "device.name", "bluez_card.02_00_00_00_00_01" },
		{ "device.description", "Fake AirPods" },
		{ "device.string", "02:00:00:00:00:01" },
		{ "api.bluez5.address", "02:00:00:00:00:01" },
		{ "media.class", "Audio/Device" },
	};
	static const struct spa_dict dict = SPA_DICT_INIT_ARRAY(items);
	struct spa_device_info info = SPA_DEVICE_INFO_INIT();
	info.change_mask = SPA_DEVICE_CHANGE_MASK_PROPS | SPA_DEVICE_CHANGE_MASK_PARAMS;
	info.props = &dict;
	info.params = card.params;
	info.n_params = 2;
	spa_device_emit_info(&card.hooks, &info);
}

static struct spa_pod *build(struct spa_pod_builder *b, uint32_t id, int i)
{
	struct spa_pod_frame f[2];
	spa_pod_builder_push_object(b, &f[0], SPA_TYPE_OBJECT_ParamProfile, id);
	spa_pod_builder_add(b,
		SPA_PARAM_PROFILE_index, SPA_POD_Int(i),
		SPA_PARAM_PROFILE_name, SPA_POD_String(profiles[i].name),
		SPA_PARAM_PROFILE_description, SPA_POD_String(profiles[i].description),
		SPA_PARAM_PROFILE_priority, SPA_POD_Int(profiles[i].priority),
		SPA_PARAM_PROFILE_available, SPA_POD_Id(SPA_PARAM_AVAILABILITY_yes), 0);
	if (profiles[i].sinks) {
		spa_pod_builder_prop(b, SPA_PARAM_PROFILE_classes, 0);
		spa_pod_builder_push_struct(b, &f[1]);
		spa_pod_builder_int(b, 1);
		spa_pod_builder_add_struct(b, SPA_POD_String("Audio/Sink"), SPA_POD_Int(1));
		spa_pod_builder_pop(b, &f[1]);
	}
	return spa_pod_builder_pop(b, &f[0]);
}

static int add_listener(void *o, struct spa_hook *l, const struct spa_device_events *e, void *data)
{
	struct spa_hook_list save;
	spa_hook_list_isolate(&card.hooks, &save, l, e, data);
	emit_info();
	spa_hook_list_join(&card.hooks, &save);
	return 0;
}

static int sync_(void *o, int seq)
{
	spa_device_emit_result(&card.hooks, seq, 0, 0, NULL);
	return 0;
}

static int enum_params(void *o, int seq, uint32_t id, uint32_t start, uint32_t num, const struct spa_pod *filter)
{
	uint32_t end = id == SPA_PARAM_EnumProfile ? N_PROFILES : id == SPA_PARAM_Profile ? 1 : 0;
	for (uint32_t i = start; i < end && i - start < num; i++) {
		uint8_t buffer[1024];
		struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buffer, sizeof(buffer));
		struct spa_result_device_params r = { .id = id, .index = i, .next = i + 1 };
		r.param = build(&b, id, id == SPA_PARAM_Profile ? card.active : (int)i);
		spa_device_emit_result(&card.hooks, seq, 0, SPA_RESULT_TYPE_DEVICE_PARAMS, &r);
	}
	return 0;
}

static int set_param(void *o, uint32_t id, uint32_t flags, const struct spa_pod *param)
{
	int index = -1;
	if (id != SPA_PARAM_Profile || !param)
		return -ENOENT;
	spa_pod_parse_object(param, SPA_TYPE_OBJECT_ParamProfile, NULL, SPA_PARAM_PROFILE_index, SPA_POD_Int(&index));
	if (index < 0 || index >= N_PROFILES)
		return -EINVAL;
	card.active = index;
	card.params[1].flags ^= SPA_PARAM_INFO_SERIAL;
	emit_info();
	return 0;
}

static const struct spa_device_methods methods = {
	SPA_VERSION_DEVICE_METHODS,
	.add_listener = add_listener, .sync = sync_, .enum_params = enum_params, .set_param = set_param,
};

int main(int argc, char *argv[])
{
	pw_init(&argc, &argv);
	struct pw_main_loop *loop = pw_main_loop_new(NULL);
	struct pw_context *context = pw_context_new(pw_main_loop_get_loop(loop), NULL, 0);
	pw_context_load_module(context, "libpipewire-module-client-device", NULL, NULL);
	struct pw_core *core = pw_context_connect(context, NULL, 0);
	if (!core)
		return 1;
	spa_hook_list_init(&card.hooks);
	card.params[0] = SPA_PARAM_INFO(SPA_PARAM_EnumProfile, SPA_PARAM_INFO_READ);
	card.params[1] = SPA_PARAM_INFO(SPA_PARAM_Profile, SPA_PARAM_INFO_READWRITE);
	card.device.iface = SPA_INTERFACE_INIT(SPA_TYPE_INTERFACE_Device, SPA_VERSION_DEVICE, &methods, &card);
	pw_core_export(core, SPA_TYPE_INTERFACE_Device, NULL, &card.device, 0);
	return pw_main_loop_run(loop);
}
