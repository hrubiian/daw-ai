#include "get_dsp.h"

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <memory>
#include <mutex>
#include <numbers>
#include <stdexcept>
#include <vector>

// AudioDSPTools' resampler header also works outside iPlug with these constants.
namespace iplug {
constexpr double PI = std::numbers::pi;
}
constexpr int DEFAULT_BLOCK_SIZE = 256;
#include "ResamplingContainer/ResamplingContainer.h"

namespace {
using Resampler = dsp::ResamplingContainer<float, 1>;

struct Model {
    std::unique_ptr<nam::DSP> dsp;
    std::unique_ptr<Resampler> resampler;
    Resampler::BlockProcessFunc process;
    std::vector<float> output;
};

// AudioDSPTools initializes the Lanczos lookup tables on the first Reset().
std::mutex resampler_setup;
}

extern "C" Model* daw_nam_load(const unsigned char* data, size_t length, unsigned rate,
                              int max_frames, char* error, size_t error_length) noexcept {
    try {
        auto config = nlohmann::json::parse(data, data + length);
        // The upstream loader assumes the required top-level fields exist.
        if (!config.at("version").is_string() || !config.at("architecture").is_string()
            || !config.at("config").is_object() || !config.at("weights").is_array()) {
            throw std::runtime_error("invalid NAM model header");
        }
        auto model = std::make_unique<Model>();
        nam::DspLoadOptions options;
        options.prewarm = false;
        model->dsp = nam::get_dsp(config, options);
        if (model->dsp->NumInputChannels() != 1 || model->dsp->NumOutputChannels() != 1) {
            throw std::runtime_error("the guitar rack requires a mono NAM capture");
        }
        const auto expected = model->dsp->GetExpectedSampleRate();
        const auto model_rate = expected > 0 ? expected : 48000.0;
        if (model_rate < 8000 || model_rate > 384000 || rate < 8000 || rate > 384000) {
            throw std::runtime_error("unsupported NAM or audio device sample rate");
        }
        auto* dsp = model->dsp.get();
        model->process = [dsp](float** in, float** out, int frames) {
            dsp->process(in, out, frames);
        };
        model->output.resize(max_frames);
        int model_frames = max_frames;
        if (std::abs(model_rate - rate) > 0.5) {
            model->resampler = std::make_unique<Resampler>(model_rate);
            {
                std::lock_guard<std::mutex> lock(resampler_setup);
                model->resampler->Reset(rate, max_frames);
            }
            model_frames = static_cast<int>(std::ceil(max_frames * model_rate / rate));
        }
        model->dsp->Reset(model_rate, model_frames);
        return model.release();
    } catch (const std::exception& exception) {
        std::snprintf(error, error_length, "%s", exception.what());
    } catch (...) {
        std::snprintf(error, error_length, "%s", "unknown NAM load error");
    }
    return nullptr;
}

extern "C" unsigned daw_nam_latency(const Model* model) noexcept {
    return model->resampler ? model->resampler->GetLatency() : 0;
}

extern "C" void daw_nam_process(Model* model, float* samples, int frames) noexcept {
    float* output = model->output.data();
    try {
        if (model->resampler) {
            model->resampler->ProcessBlock(&samples, &output, frames, std::ref(model->process));
        } else {
            model->process(&samples, &output, frames);
        }
        std::copy_n(output, frames, samples);
    } catch (...) {
        std::fill_n(samples, frames, 0.0f);
    }
}

extern "C" void daw_nam_free(Model* model) noexcept {
    delete model;
}
