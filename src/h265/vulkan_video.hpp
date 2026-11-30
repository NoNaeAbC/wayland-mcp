#pragma once

#include "h265/frame_vaapi.hpp"
#include <vulkan/vulkan_core.h>

namespace video_editor::h265::decoder {
	struct Parsed_Decode_Frame;
}

namespace video_editor::h265::vulkan_video {
	struct Encode_Rate {
		std::uint32_t _frame_rate;
		std::uint32_t _target_bitrate;
		bool _automatic_bitrate = false;
		std::uint32_t _gop_length = 1;
	};

	struct Compute_Device {
		VkPhysicalDevice _physical;
		VkDevice _device;
		VkQueue _queue;
		std::uint32_t _family;
		std::uint32_t _encode_family;
	};

	class Stream_Encoder : public H265_Encode_Context {
	public:
		[[nodiscard]] virtual Compute_Device compute_device() const = 0;
		[[nodiscard]] virtual VkSemaphore input_ready() const = 0;
		[[nodiscard]] virtual Result<H265_Encoded_Picture>
		encode_buffer(VkBuffer planes, std::uint64_t ready_value, const H265_Encode_Picture &picture) = 0;
	};

	[[nodiscard]] std::uint32_t encode_formats(const char *device, std::span<const Frame_Format> formats, bool vbr);
	[[nodiscard]] std::uint32_t stream_formats(const char *device, std::span<const Frame_Format> formats);
	[[nodiscard]] std::uint32_t decode_formats(const char *device, std::span<const Frame_Format> formats);
	[[nodiscard]] Result<std::unique_ptr<H265_Encode_Context>>
	create_encoder(const char *device, Frame_Layout layout, Encode_Rate rate);
	[[nodiscard]] Result<std::unique_ptr<Stream_Encoder>>
	create_stream_encoder(const char *device, Frame_Layout layout, Encode_Rate rate);

	// The caller validates the full bitstream and verifies the returned reconstruction.
	[[nodiscard]] Result<std::vector<std::uint32_t>>
	decode_idr(const char *device, Frame_Layout layout, const decoder::Parsed_Decode_Frame &picture,
			   std::span<const std::uint8_t> bitstream, bool alpha = false);
}
