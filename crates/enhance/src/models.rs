//! The enhancement models: what each is, where it comes from, and how it is pinned. The downloader
//! itself (mirrors, resuming, size and SHA-256 checks, pure-Rust HTTPS) is `lightcraft-fetch`;
//! what to download belongs to the feature, as for SAM 3 (`lightcraft-segment`) and the search
//! models (`lightcraft-vision`). The weights are never part of LightCraft: the user asks for them
//! and sees the licence first.

use lightcraft_fetch::FileSpec;

/// One downloadable enhancement model.
#[derive(Debug)]
pub struct ModelSpec {
    /// Stable id: the folder under `models/` in the settings folder, and the id in commands.
    pub id: &'static str,
    /// The model's name in messages.
    pub label: &'static str,
    /// What it does for the user.
    pub purpose: &'static str,
    pub files: &'static [FileSpec<'static>],
    /// Environment variable with extra mirrors (base URLs separated by commas, spaces or
    /// newlines), tried before the built-in ones.
    pub mirrors_env: &'static str,
    /// Where LightCraft itself downloads the model from, in order (base URLs: file `f` is at
    /// `<base>/<f>`). May be empty: then the user's own mirrors are needed.
    pub default_mirrors: &'static [&'static str],
    /// The weights' licence, as named in the consent dialog.
    pub licence: &'static str,
    pub licence_url: &'static str,
    /// Who made the model, for the credit the licence may require.
    pub credit: &'static str,
    /// Where the model is described (its page), shown next to the licence.
    pub home_url: &'static str,
    /// A diffusion model of several folders (`unet/`, `vae/`, …; its files are its parts', and
    /// [`ModelSpec::files`] is empty), see `lightcraft_diffuse::models`.
    pub diffusion: Option<&'static lightcraft_diffuse::models::Spec>,
    /// The licence restricts how the model may be used (an OpenRAIL licence's list of uses that
    /// aren't allowed): the consent says so.
    pub restricted: bool,
}

/// One folder of a model's files: its name under the model's folder (`""`: the folder itself),
/// the files, and where it comes from (base URLs: file `f` is at `<base>/<f>`).
pub struct Part {
    pub dir: &'static str,
    pub files: &'static [FileSpec<'static>],
    pub builtin: Vec<String>,
}

impl ModelSpec {
    /// Total size of the pinned files, in bytes.
    pub fn bytes(&self) -> u64 {
        self.parts().iter().flat_map(|p| p.files.iter()).filter_map(|f| f.size).sum()
    }

    /// The folders the model's files go in, with their built-in download locations.
    pub fn parts(&self) -> Vec<Part> {
        let mut out = Vec::new();
        if !self.files.is_empty() {
            out.push(Part { dir: "", files: self.files, builtin: self.default_mirrors.iter().map(|m| m.to_string()).collect() });
        }
        if let Some(d) = self.diffusion {
            out.extend(d.parts.iter().map(|p| Part { dir: p.dir, files: p.files, builtin: vec![p.url(d)] }));
        }
        out
    }

    /// Where part `p` downloads from: each of the user's `mirrors` (laid out as the model's
    /// repository is, so the part is in its `<dir>/` there), then, unless `builtin` is false, the
    /// part's own location.
    pub fn part_mirrors(&self, p: &Part, mirrors: &[String], builtin: bool) -> Vec<String> {
        let user = mirrors.iter().map(|m| if p.dir.is_empty() { m.clone() } else { format!("{m}/{}", p.dir) });
        let user: Vec<String> = user.collect();
        let own = if builtin { p.builtin.clone() } else { Vec::new() };
        user.into_iter().chain(own).fold(Vec::new(), |mut v, m| {
            if !v.contains(&m) {
                v.push(m);
            }
            v
        })
    }

    /// The mirrors to try, in order: `env`'s (the value of [`Self::mirrors_env`]), then the
    /// mirrors file's, then [`Self::default_mirrors`].
    pub fn mirrors(&self, env: Option<&str>, file: Option<&std::path::Path>) -> Vec<String> {
        lightcraft_fetch::mirrors(env, file, self.default_mirrors)
    }

    /// What to tell the user when there is nowhere to download from.
    pub fn no_mirrors_message(&self) -> String {
        format!(
            "no download location is configured for the {} model in this build (set {}, or put the files in the model folder yourself; see docs/ai-masks.md)",
            self.label, self.mirrors_env
        )
    }
}

/// Nomos Uni SPAN 2×: AI Super Resolution (see [`crate::Span`]).
///
/// Downloaded straight from its author's Hugging Face repository (public, no account needed):
/// LightCraft hosts nothing. The file is pinned, so a changed or tampered file is refused.
pub const NOMOS_SPAN_2X: ModelSpec = ModelSpec {
    id: "nomos-span-2x",
    label: "Nomos Uni SPAN 2×",
    purpose: "Super Resolution (Photo → Enhance)",
    files: &[FileSpec {
        name: "2xNomosUni_span_multijpg.safetensors",
        size: Some(4_461_056),
        sha256: Some("bee2a9c082f2b8f6e7f5db504b36593c24a1a959511f587114c399ca58b9c92c"),
        max: 4_461_056,
    }],
    mirrors_env: "LIGHTCRAFT_NOMOS_SPAN_MIRRORS",
    default_mirrors: &["https://huggingface.co/Phips/2xNomosUni_span_multijpg/resolve/main"],
    licence: "CC-BY-4.0",
    licence_url: "https://creativecommons.org/licenses/by/4.0/",
    credit: "Nomos Uni SPAN by Philip Hofmann (Phips)",
    home_url: "https://huggingface.co/Phips/2xNomosUni_span_multijpg",
    diffusion: None,
    restricted: false,
};

/// MI-GAN: AI Remove (see `lightcraft_erase`, which pins the file and says where it comes from).
pub const MIGAN: ModelSpec = ModelSpec {
    id: lightcraft_erase::ID,
    label: lightcraft_erase::LABEL,
    purpose: "AI Remove (Remove tool ▸ Generative AI) and Generative Expand (Crop ▸ Expand)",
    files: &[FileSpec {
        name: lightcraft_erase::FILE,
        size: Some(lightcraft_erase::FILE_SIZE),
        sha256: Some(lightcraft_erase::FILE_SHA256),
        max: lightcraft_erase::FILE_SIZE,
    }],
    mirrors_env: "LIGHTCRAFT_MIGAN_MIRRORS",
    default_mirrors: &[lightcraft_erase::BASE_URL],
    licence: lightcraft_erase::LICENCE,
    licence_url: lightcraft_erase::LICENCE_URL,
    credit: lightcraft_erase::CREDIT,
    home_url: lightcraft_erase::HOME_URL,
    diffusion: None,
    restricted: false,
};

/// LaMa: Generative Expand's larger model (see `lightcraft_erase::lama`, which pins the file and
/// says where it comes from). 208 MB and about ten times MI-GAN's time per pass: computers, and
/// phones with the memory for it (the engine's device profile decides).
pub const LAMA: ModelSpec = ModelSpec {
    id: lightcraft_erase::lama::ID,
    label: lightcraft_erase::lama::LABEL,
    purpose: "Generative Expand (Crop ▸ Expand), best for wide areas",
    files: &[FileSpec {
        name: lightcraft_erase::lama::FILE,
        size: Some(lightcraft_erase::lama::FILE_SIZE),
        sha256: Some(lightcraft_erase::lama::FILE_SHA256),
        max: lightcraft_erase::lama::FILE_SIZE,
    }],
    mirrors_env: "LIGHTCRAFT_LAMA_MIRRORS",
    default_mirrors: &[lightcraft_erase::lama::BASE_URL],
    licence: lightcraft_erase::lama::LICENCE,
    licence_url: lightcraft_erase::lama::LICENCE_URL,
    credit: lightcraft_erase::lama::CREDIT,
    home_url: lightcraft_erase::lama::HOME_URL,
    diffusion: None,
    restricted: false,
};

/// A diffusion model for Generative Expand (`lightcraft_diffuse::models`, which pins every file).
const fn diffusion(d: &'static lightcraft_diffuse::models::Spec, purpose: &'static str, restricted: bool) -> ModelSpec {
    ModelSpec {
        id: d.id,
        label: d.label,
        purpose,
        files: &[],
        mirrors_env: d.mirrors_env,
        default_mirrors: &[],
        licence: d.licence,
        licence_url: d.licence_url,
        credit: d.credit,
        home_url: d.home_url,
        diffusion: Some(d),
        restricted,
    }
}

/// Stable Diffusion 1.5 Inpainting: draws new detail; computers, and phones with a GPU and the
/// memory for it.
pub const SD15: ModelSpec = diffusion(&lightcraft_diffuse::models::SD15, "Generative Expand (Crop ▸ Expand): draws new detail at 512 pixels", true);
/// SDXL Inpainting: the most detail; computers with a GPU and 16 GB or more.
pub const SDXL: ModelSpec = diffusion(&lightcraft_diffuse::models::SDXL, "Generative Expand (Crop ▸ Expand): the most detail, 1024 pixels", true);
/// Kandinsky 2.2 Inpaint: draws new detail, Apache-2.0; computers with 16 GB or more.
pub const KANDINSKY: ModelSpec = diffusion(
    &lightcraft_diffuse::models::KANDINSKY,
    "Generative Expand (Crop ▸ Expand): draws new detail at 768 pixels, conditioned on the photo",
    false,
);

/// One size of Depth Anything 3 (see `lightcraft_depth`, which pins the files and says where they come from): the
/// graph and its weights, which come together, never alone.
macro_rules! depth_spec {
    ($size:expr, $env:literal) => {{
        // (evaluated while compiling: a size without ONNX files fails the build here, never at run time)
        #[allow(clippy::expect_used)]
        const GRAPH: lightcraft_depth::Pinned = $size.graph().expect("an ONNX size has a graph");
        #[allow(clippy::expect_used)]
        const DATA: lightcraft_depth::Pinned = $size.data().expect("an ONNX size has weights");
        #[allow(clippy::expect_used)]
        const URL: &str = $size.base_url().expect("an ONNX size has a download");
        ModelSpec {
            id: $size.id(),
            label: $size.label(),
            purpose: "Lens Blur and Depth Range masks on photos without depth data of their own",
            files: &[
                FileSpec { name: GRAPH.name, size: Some(GRAPH.size), sha256: Some(GRAPH.sha256), max: GRAPH.size },
                FileSpec { name: DATA.name, size: Some(DATA.size), sha256: Some(DATA.sha256), max: DATA.size },
            ],
            mirrors_env: $env,
            default_mirrors: &[URL],
            licence: lightcraft_depth::LICENCE,
            licence_url: lightcraft_depth::LICENCE_URL,
            credit: lightcraft_depth::CREDIT,
            home_url: lightcraft_depth::HOME_URL,
            diffusion: None,
            restricted: false,
        }
    }};
}

/// Depth Anything 3 Small, the default size: Lens Blur's depth for photos without depth data of their own.
pub const DEPTH_SMALL: ModelSpec = depth_spec!(lightcraft_depth::Size::Small, "LIGHTCRAFT_DEPTH_MIRRORS");
/// Depth Anything 3 Base: finer edges than Small, four times the download.
pub const DEPTH_BASE: ModelSpec = depth_spec!(lightcraft_depth::Size::Base, "LIGHTCRAFT_DEPTH_BASE_MIRRORS");

/// Depth Anything V2 Small on the GPU (the one size that has a GPU port): the same network from the original weights, several times faster than the CPU
/// file where there is a GPU for it (a Mac, an iPhone). A model of its own, beside the CPU one.
pub const DEPTH_GPU: ModelSpec = ModelSpec {
    id: lightcraft_depth::GPU_ID,
    label: lightcraft_depth::GPU_LABEL,
    purpose: "Lens Blur and Depth Range masks on the graphics processor: faster and a little more exact than the CPU model",
    files: &[FileSpec {
        name: lightcraft_depth::GPU_FILE,
        size: Some(lightcraft_depth::GPU_FILE_SIZE),
        sha256: Some(lightcraft_depth::GPU_FILE_SHA256),
        max: lightcraft_depth::GPU_FILE_SIZE,
    }],
    mirrors_env: "LIGHTCRAFT_DEPTH_GPU_MIRRORS",
    default_mirrors: &[lightcraft_depth::GPU_BASE_URL],
    licence: "Apache-2.0",
    licence_url: lightcraft_depth::GPU_LICENCE_URL,
    credit: lightcraft_depth::GPU_CREDIT,
    home_url: lightcraft_depth::GPU_HOME_URL,
    diffusion: None,
    restricted: false,
};

/// MoGe-2 ViT-S with its normal head (see `lightcraft_depth::surface`, which pins the file and says where it comes
/// from): the shape Relight lights, finer than the depth's slope.
pub const SURFACE: ModelSpec = ModelSpec {
    id: lightcraft_depth::surface::ID,
    label: lightcraft_depth::surface::LABEL,
    purpose: "Relight: which way each part of the photo faces, so the light follows its shapes",
    files: &[FileSpec {
        name: lightcraft_depth::surface::FILE.name,
        size: Some(lightcraft_depth::surface::FILE.size),
        sha256: Some(lightcraft_depth::surface::FILE.sha256),
        max: lightcraft_depth::surface::FILE.size,
    }],
    mirrors_env: "LIGHTCRAFT_SURFACE_MIRRORS",
    default_mirrors: &[lightcraft_depth::surface::BASE_URL],
    licence: lightcraft_depth::surface::LICENCE,
    licence_url: lightcraft_depth::surface::LICENCE_URL,
    credit: lightcraft_depth::surface::CREDIT,
    home_url: lightcraft_depth::surface::HOME_URL,
    diffusion: None,
    restricted: false,
};

/// DDColor (Kang et al., ICCV 2023; code and weights Apache-2.0, read 2026-11-10 at the home page and on the authors'
/// Hugging Face models, which say apache-2.0; trained on ImageNet) converted to Core ML: Colorize's model, which a native
/// frontend on Apple's systems runs itself (see [`HOST_RUN`]). The three files of an `.mlpackage`, flat (the frontend
/// puts them back in the package's folders); their pins are the files the conversion made, which the frontend's own
/// mirror serves (no default: there is no author repository of a Core ML conversion).
macro_rules! ddcolor_spec {
    ($id:literal, $label:literal, $purpose:literal, $manifest:expr, $model:expr, $weights:expr) => {
        ModelSpec {
            id: $id,
            label: $label,
            purpose: $purpose,
            files: &[
                FileSpec { name: "Manifest.json", size: Some($manifest.0), sha256: Some($manifest.1), max: $manifest.0 },
                FileSpec { name: "model.mlmodel", size: Some($model.0), sha256: Some($model.1), max: $model.0 },
                FileSpec { name: "weight.bin", size: Some($weights.0), sha256: Some($weights.1), max: $weights.0 },
            ],
            mirrors_env: "LIGHTCRAFT_DDCOLOR_MIRRORS",
            default_mirrors: &[],
            licence: "Apache-2.0",
            licence_url: "https://github.com/piddnad/DDColor/blob/master/LICENSE",
            credit: "Xiaoyang Kang, Tao Yang, Wenqi Ouyang, Peiran Ren, Lingzhi Li, Xuansong Xie (DDColor, DAMO Academy)",
            home_url: "https://github.com/piddnad/DDColor",
            diffusion: None,
            restricted: false,
        }
    };
}

/// DDColor Tiny (`ddcolor_paper_tiny`, ConvNeXt-T): Colorize on phones.
pub const DDCOLOR_TINY: ModelSpec = ddcolor_spec!(
    "ddcolor-tiny",
    "DDColor Tiny",
    "Colorize: colours for black-and-white photos (the small model, for phones)",
    (617, "1700ddcee54824e2229503197be2a9f8c38af35ac9004d69204de8b320e39b48"),
    (315_694, "293f90f7c3a0a989f74edd33481927534e0e89ba4d4c750ea44128c442689d57"),
    (120_975_324, "e4c0a38e521c8bd5b502ea390417e9cccc42dcbeb8e7d4b3c7586283ab67585b")
);
/// DDColor (`ddcolor_modelscope`, ConvNeXt-L, the authors' default): Colorize's first large model. It paints more colour
/// than photographs have, so [`DDCOLOR_ARTISTIC`] took its place; kept so a copy already downloaded stays listed and can
/// be deleted.
pub const DDCOLOR_LARGE: ModelSpec = ddcolor_spec!(
    "ddcolor-large",
    "DDColor",
    "Colorize: colours for black-and-white photos (the large model: more even, truer colours)",
    (617, "66132f85e2eec13314b7b370adc8164721c0965ae97d6c295361b1b190fc30cc"),
    (404_548, "cc77ae4226174984b083aaf272dfc3e0ceabebcedc56670ec666a4dd7eab88a7"),
    (466_715_420, "7ea119f08792d701ce5ead961c4105d4bd6c52dc45aed1cc34a58a11defba8bd")
);

/// DDColor Artistic (`ddcolor_artistic`, ConvNeXt-L; apache-2.0 on its Hugging Face page, read 2026-11-12; trained on
/// ImageNet and the authors' own artistic pictures): the checkpoint whose colours are the most like photographs' of the
/// four (`docs/colorize.md`), Colorize's large model since then.
pub const DDCOLOR_ARTISTIC: ModelSpec = ddcolor_spec!(
    "ddcolor-artistic",
    "DDColor Artistic",
    "Colorize: colours for black-and-white photos (the large model: the most natural colours)",
    (617, "6a312ae7155f0f493a42979eeb6d60f6876d321506dd598e7e0134ff019a8dbd"),
    (404_548, "220da2d8337f7ac2dc79276919067f132a2382d1372f397ebd378f82e989739a"),
    (466_715_420, "09f2ce82017271423c1ef7f0f6e746ebc8a709e19ae11574226033a1af51f8a2")
);

/// MI-GAN converted to Core ML (fp16, 512 × 512; `tools/coreml_convert.py`) for a frontend that runs it itself on the GPU
/// (`lightcraft_erase::HostEraser`, card #516): 18 ms and 0.44 J a pass on an M1 Max against rten's 0.40 s and 4.5 J,
/// within 3 levels of 255 of onnxruntime's answer. The weights' MIT licence travels with them (`LICENSE.txt` beside the
/// files on the mirror).
pub const MIGAN_COREML: ModelSpec = ModelSpec {
    id: lightcraft_erase::HOST_ID,
    label: "MI-GAN (Core ML)",
    purpose: "AI Remove and Generative Expand, run by this device's own machine-learning hardware (the quickest, for a tenth of the energy)",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("22619b6152c6aa4d448aeffc95bef7707956468c71089ead184cff4cb82dbac4"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(199_491),
            sha256: Some("6983610b53949884f024035ac1134b987f82226adb966532fa2f82230d189595"),
            max: 199_491,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(13_954_944),
            sha256: Some("8b696ff75c01c902cf210a0d42355760587179ad43da22a8dee3470e80c06588"),
            max: 13_954_944,
        },
    ],
    mirrors_env: "LIGHTCRAFT_MIGAN_COREML_MIRRORS",
    default_mirrors: &[],
    licence: lightcraft_erase::LICENCE,
    licence_url: lightcraft_erase::LICENCE_URL,
    credit: lightcraft_erase::CREDIT,
    home_url: lightcraft_erase::HOME_URL,
    diffusion: None,
    restricted: false,
};

/// Depth Anything 3 Small converted to Core ML (`tools/coreml/convert_depth.py` in the native frontend's repository: the
/// camera heads removed, fp16, one function per input size of `lightcraft_depth::HOST_SIZES`, the weights shared) for a
/// frontend that runs it itself on its neural accelerator (`lightcraft_depth::Estimator::host`, card #516): 0.10 s and
/// 0.03 J of CPU on an M1 Max against rten's 0.47 s and 10.8 J, its nearness within 1 % of the range of onnxruntime's
/// fp32 answer. The weights' Apache-2.0 licence travels with them (`LICENSE.txt` beside the files on the mirror).
pub const DEPTH_COREML: ModelSpec = ModelSpec {
    id: lightcraft_depth::HOST_ID,
    label: "Depth Anything 3 Small (Core ML)",
    purpose: "Lens Blur and Depth Range masks: depth estimated by this device's own machine-learning hardware (the quickest, for a fraction of the energy)",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("0da54ad96c9a5f38bb77f680f188de7df5931722d5c434312f091d92570e0756"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(2_493_515),
            sha256: Some("3c9600d7c043278b578ebace8f1fe0b24ecd83beb55185339f9033557c7beb19"),
            max: 2_493_515,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(65_696_512),
            sha256: Some("c4d29451cd717ec6e0569ab1e1a5a6c0597b6a9bea9eaef88fe8969714525f7c"),
            max: 65_696_512,
        },
    ],
    mirrors_env: "LIGHTCRAFT_DEPTH_COREML_MIRRORS",
    default_mirrors: &[],
    licence: lightcraft_depth::LICENCE,
    licence_url: lightcraft_depth::LICENCE_URL,
    credit: lightcraft_depth::CREDIT,
    home_url: lightcraft_depth::HOME_URL,
    diffusion: None,
    restricted: false,
};

/// Depth Anything 3 Mono Large converted to Core ML (`tools/coreml/convert_depth_large.py` in the native frontend's
/// repository: the authors' PyTorch weights, fp16, one function per `lightcraft_depth::HOST_SIZES` size sharing them, the
/// sky put at the far end inside the network): Lens Blur's Large size, which only that frontend runs, on the GPU. Its
/// nearness within 0.1 % (mean) of the fp32 PyTorch model's at every size.
pub const DEPTH_LARGE_COREML: ModelSpec = ModelSpec {
    id: lightcraft_depth::LARGE_HOST_ID,
    label: "Depth Anything 3 Mono Large (Core ML)",
    purpose: "Lens Blur and Depth Range masks, the Large size: the finest edges, estimated on this device's graphics processor",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("86d1857f6e8638d4170924f7aebfaba842303007e7c4e2bd13dd3a224978641a"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(2_107_292),
            sha256: Some("057f5e588e9e7acb6bef671d54e8f3a4772d543c7afae15de1928c47fd723f22"),
            max: 2_107_292,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(697_903_232),
            sha256: Some("2c5aff0c3d2a6c786a73556cbb2d5233e1f84418e94a81ec8ae472c18687cc01"),
            max: 697_903_232,
        },
    ],
    mirrors_env: "LIGHTCRAFT_DEPTH_LARGE_COREML_MIRRORS",
    default_mirrors: &[],
    licence: lightcraft_depth::LICENCE,
    licence_url: lightcraft_depth::LARGE_LICENCE_URL,
    credit: "Depth Anything 3 by Haotong Lin, Sili Chen, Jun Hao Liew, Donny Y. Chen, Zhenyu Li, Guang Shi, Jiashi Feng and Bingyi Kang (ByteDance Seed)",
    home_url: lightcraft_depth::HOME_URL,
    diffusion: None,
    restricted: false,
};

/// Falconsai's sensitive-content classifier (`lightcraft_vision::nsfw`, a ViT-B/16 at 224 px) converted to Core ML
/// (`tools/coreml/convert_vision.py` in the native frontend's repository: fp16, the logits out) for a frontend that runs it
/// on its neural accelerator (`Nsfw::host`, card #516). On 34 photos its probability stayed within 0.0001 of the fp32
/// model's (15 ms a photo on an M1 Max), so its scores are the model's own (`falconsai-nsfw`) and nothing is checked again.
pub const NSFW_COREML: ModelSpec = ModelSpec {
    id: "falconsai-nsfw-coreml",
    label: "Falconsai NSFW (Core ML)",
    purpose: "Sensitive Content: photos checked by this device's own machine-learning hardware (the quickest, for a fraction of the energy)",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("4bd1b4d978b81c3805febbb25389124c74a93bfaed8ad4fa567c5cc6e35eeb7f"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(132_728),
            sha256: Some("fc35f829f00c728caee7cfd6c155ceea421c174ad62361e8727077f063d3253b"),
            max: 132_728,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(171_613_184),
            sha256: Some("244aa506b0bff91c8f976e5c89527660a97385dc1a0d9ac079cddb4803c5558a"),
            max: 171_613_184,
        },
    ],
    mirrors_env: "LIGHTCRAFT_NSFW_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "Apache License 2.0",
    licence_url: "https://huggingface.co/Falconsai/nsfw_image_detection",
    credit: "Falconsai",
    home_url: "https://huggingface.co/Falconsai/nsfw_image_detection",
    diffusion: None,
    restricted: false,
};

/// AdamCodd's larger sensitive-content classifier (384 px) converted likewise: within 0.0005 of the fp32 model's
/// probability on 34 photos, 43 ms a photo; its scores are the model's own (`adamcodd-nsfw-384`).
pub const NSFW_LARGE_COREML: ModelSpec = ModelSpec {
    id: "adamcodd-nsfw-384-coreml",
    label: "AdamCodd NSFW 384 (Core ML)",
    purpose: "Sensitive Content, more accurate: photos checked by this device's own machine-learning hardware",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("ed6a0b03cf1d663e8cca264abcef22859e97c1622cd48c9a2563429ce94bada5"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(132_728),
            sha256: Some("71e2b30754658586735bb68a239b1782e79b61d01e96ccc540ffae308df8542a"),
            max: 132_728,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(172_196_864),
            sha256: Some("b8446884bfb8ab757bf3c06ad8e1ab11ece61c61208ae965abde2c9b619c61ee"),
            max: 172_196_864,
        },
    ],
    mirrors_env: "LIGHTCRAFT_NSFW_LARGE_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "Apache License 2.0",
    licence_url: "https://huggingface.co/AdamCodd/vit-base-nsfw-detector",
    credit: "AdamCodd",
    home_url: "https://huggingface.co/AdamCodd/vit-base-nsfw-detector",
    diffusion: None,
    restricted: false,
};

/// SigLIP 2 B/16's image tower converted likewise, for indexing photos for search beside the full model (whose text
/// tower reads the queries): on 34 photos its embeddings were at a cosine of 0.9994 or more to the fp32 model's, every
/// one of 16 queries found the same best photo and 15 the same five (the other swapped two that tied within 0.0002),
/// 15 ms a photo; the index keeps the vectors it has (`siglip2-b16-224`).
pub const SIGLIP_IMAGE_COREML: ModelSpec = ModelSpec {
    id: "siglip2-b16-224-image-coreml",
    label: "SigLIP 2 image encoder (Core ML)",
    purpose: "Search: photos described by this device's own machine-learning hardware (with SigLIP 2, which reads the queries)",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("51ffc716f8745542d3f192ab2bf0794c7f66467ecc382da45e033aaf06256940"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(143_280),
            sha256: Some("abec5fba08db1fa73417572080eaec034315898a9c3f0d57b54d0ec8917c1f98"),
            max: 143_280,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(184_600_640),
            sha256: Some("3bec6f05f9ee51d1285ed0b97aa0fde6e912bdf4eb308f17ba3bb00f1824a0ac"),
            max: 184_600_640,
        },
    ],
    mirrors_env: "LIGHTCRAFT_SIGLIP_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "Apache License 2.0",
    licence_url: "https://huggingface.co/google/siglip2-base-patch16-224",
    credit: "Google",
    home_url: "https://huggingface.co/google/siglip2-base-patch16-224",
    diffusion: None,
    restricted: false,
};

/// The YuNet face detector converted likewise (`tools/coreml/convert_faces.py`: its twelve outputs one after another),
/// run in place of the interpreter's kernels for the pinned YuNet: over 44 photos it found the same 109 of 110 faces
/// (the other sat on the score line), boxes within 1.7 pixels of the 640 square, 9 ms a photo.
pub const YUNET_COREML: ModelSpec = ModelSpec {
    id: "yunet-2023mar-coreml",
    label: "YuNet face detector (Core ML)",
    purpose: "People: faces found by this device's own machine-learning hardware (with YuNet)",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("0ad9c2fa85ffde3b68e175fcdee84da8a4c9b7da718b525e8a6c10a648c9633c"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(86_370),
            sha256: Some("3aa1abd36d74f135f8be81ad4029b6ac06899c1ee985a400fb50a91db5e5e43e"),
            max: 86_370,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(112_020),
            sha256: Some("d6296bc3ae3048bf3815ef7df8ee934fde48018276c0b2278f93ba359556103b"),
            max: 112_020,
        },
    ],
    mirrors_env: "LIGHTCRAFT_YUNET_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "MIT License",
    licence_url: "https://huggingface.co/opencv/face_detection_yunet",
    credit: "Shiqi Yu",
    home_url: "https://huggingface.co/opencv/face_detection_yunet",
    diffusion: None,
    restricted: false,
};

/// The SFace face recogniser converted likewise, for the pinned SFace: its embeddings at a cosine of 0.99998 to the CPU's
/// (3 of 5,886 pairs of faces moved across the same-person line, all on it), 4 ms a face.
pub const SFACE_COREML: ModelSpec = ModelSpec {
    id: "sface-2021dec-coreml",
    label: "SFace face recogniser (Core ML)",
    purpose: "People: faces told apart by this device's own machine-learning hardware (with SFace)",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("7841bb8e31615d92cb6d7f376362819e6c01af2acece01f6006162db10e56ae8"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(53_315),
            sha256: Some("8d73c36f525578dd6db37b262f8b718400745b40dc3fe655fdc562679ede10d8"),
            max: 53_315,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(19_296_256),
            sha256: Some("da6e1df3d429ce35e63cca8e4d8cc1b977545e46dd52333a8ff9238d96e04b95"),
            max: 19_296_256,
        },
    ],
    mirrors_env: "LIGHTCRAFT_SFACE_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "Apache License 2.0",
    licence_url: "https://huggingface.co/opencv/face_recognition_sface",
    credit: "BUPT",
    home_url: "https://huggingface.co/opencv/face_recognition_sface",
    diffusion: None,
    restricted: false,
};

/// Apple's DMS46 material segmentation net (Upchurch and Niu, ECCV 2022; 46 kinds of material), converted to Core ML
/// (512 × 512, fp16, answers the class probabilities at a quarter of the size): Relight's
/// Materials, which a frontend runs itself. The weights are Apple's software under Apple's source licence (use, modify and
/// redistribute, binary included; read 2026-11-26 in the dataset repository's `LICENSE.txt`); the dataset's labels they
/// were trained on are CC BY-NC 4.0, and whether that reaches the weights is the maintainer's call (accepted 2026-11-26).
/// The licence text travels with the files on the mirror (`LICENSE.txt`).
pub const DMS46_COREML: ModelSpec = ModelSpec {
    id: "dms46-coreml",
    label: "Material model (DMS46, Core ML)",
    purpose: "Relight: what each surface is made of (metal, glass, cloth, skin, water, sky...), so the light lands on it as it would",
    files: &[
        FileSpec {
            name: "Manifest.json",
            size: Some(617),
            sha256: Some("a1ac30aab60c0c2e27019d1848b14e27ee6ad5cd0a657b0855849b92002f9f03"),
            max: 617,
        },
        FileSpec {
            name: "model.mlmodel",
            size: Some(144_456),
            sha256: Some("f5756f9a3beee469232ff064107ee92b5ae227f810fc277947e967f3d8a0d4e2"),
            max: 144_456,
        },
        FileSpec {
            name: "weight.bin",
            size: Some(93_407_644),
            sha256: Some("783b8dfca5059ecd5a1b1a038f4406b0e793ab5b07a6f80656b9232a8d362263"),
            max: 93_407_644,
        },
    ],
    mirrors_env: "LIGHTCRAFT_DMS46_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "Apple source licence (labels CC BY-NC 4.0)",
    licence_url: "https://github.com/apple/ml-dms-dataset/blob/main/LICENSE.txt",
    credit: "Paul Upchurch and Ransen Niu, Apple (DMS, ECCV 2022)",
    home_url: "https://github.com/apple/ml-dms-dataset",
    diffusion: None,
    restricted: false,
};

/// A pinned file of a frontend's model.
const fn pin(name: &'static str, size: u64, sha256: &'static str) -> FileSpec<'static> {
    FileSpec { name, size: Some(size), sha256: Some(sha256), max: size }
}

/// The files of [`SD15_COREML`], flat: each network's compiled Core ML package (`<Network>.mlmodelc/…`) as
/// `<Network>.coremldata.bin`, `.metadata.json`, `.model.mil`, `.weight.bin` and `.analytics.bin` (the frontend puts the
/// package's folders back), and CLIP's tokenizer.
const SD15_COREML_FILES: &[FileSpec<'static>] = &[
    pin("TextEncoder.analytics.bin", 243, "75be201a7c29994d9fbc1bf1b6956dfa758893193386958dee104bc01b86999d"),
    pin("TextEncoder.coremldata.bin", 1157, "589ce269ce4e76206d0ea68ee136996889f7a11289bbf4b28aff381e7e89202c"),
    pin("TextEncoder.metadata.json", 3314, "b0db039bd663d2498fdf129ece4f30a870053d4a82f12fe733a1d651b4682fa5"),
    pin("TextEncoder.model.mil", 178467, "2d126a2f5c427d93bc4caa39739b483f5291f8aa5d5428693c9923e4929ef012"),
    pin("TextEncoder.weight.bin", 139910080, "01d5eaa15466582ca00314a1996d16674f7aded5cae78204958ef916ea10ec10"),
    pin("Unet.analytics.bin", 243, "d065612e065b4cb2cc7171a15361b9fc8a6e1429a6f1d1b30e5227f554a87cf6"),
    pin("Unet.coremldata.bin", 1590, "3fe341b8d2b04fe4d5343648527cbd81ed8dcd9893d56c4d778cf3a32a8de642"),
    pin("Unet.metadata.json", 4274, "ecb0060a1e5dd3177b8f29ddee4a17cb1804f1f4cf04a4edf08e17de04619f27"),
    pin("Unet.model.mil", 977214, "3a9f9bb57aa144a4d8ad64871ec9bcbf1e4b47b89595e5a8ddeaca9b64bb1962"),
    pin("Unet.weight.bin", 645336256, "95359a651d5c24e0c60d0d11d82170cc1b8fd324c5b19c72047e18b3542f766b"),
    pin("VAEDecoder.analytics.bin", 243, "9e3e988ff3835543fdc617b62682b7981555ddb8f222012ccf00d4461c11ebf1"),
    pin("VAEDecoder.coremldata.bin", 1084, "c48321e41175bcbd5ef4c902ff015e09cd0e121bdb096bf5351c5e520861d18d"),
    pin("VAEDecoder.metadata.json", 3011, "4cc851b0757ff7162baae1195215bd4d39d5daca7bf366b20df2fe25937cfcaa"),
    pin("VAEDecoder.model.mil", 194902, "f3c0c085f25e3379c8010ceb7e7dbae54bf5d188e75495894216fe825382e282"),
    pin("VAEDecoder.weight.bin", 98993280, "ca45a093443d3a9719c5f7c61010315e94ffc8019eff27a0eeb52075a05ac752"),
    pin("VAEEncoder.analytics.bin", 243, "fe1bfeb9218de6f1c9c5519b66ddeb7b9c542910feacd525cc724856a9874069"),
    pin("VAEEncoder.coremldata.bin", 1088, "fae86f6c074c721ce3bac292ffef82e75668f6b058ebbc7beb3ccfdd9cee694c"),
    pin("VAEEncoder.metadata.json", 2995, "f9a42537b74d6bd7ad2c39a419b6119ee5e06697074a4e1c911407029d1dc0a4"),
    pin("VAEEncoder.model.mil", 149285, "0776b04f59518869f41a44f753c5bb89cad121bf5248b2650ddef178289146de"),
    pin("VAEEncoder.weight.bin", 68338112, "71bf826e5ee1b455462aff0b34e3a469f5f58955ae715708962b1d81db92dc64"),
    pin("merges.txt", 524619, "9fd691f7c8039210e0fced15865466c65820d09b63988b0174bfe25de299051a"),
    pin("vocab.json", 1059962, "e089ad92ba36837a0d31433e555c8f45fe601ab5c221d4f607ded32d9f7a4349"),
];

/// Stable Diffusion 1.5 Inpainting converted to Core ML, for a frontend that runs it itself on its neural accelerator
/// (`lightcraft_diffuse::coreml`, which keeps the tokens, the steps and the seam): the UNet and the text encoder palettized
/// to 6 bits, the VAE in 16 bits, 512 × 512 (about 0.95 GB against the 2.1 GB of [`SD15`], and about 50 MB of the app's
/// footprint on the Neural Engine, where candle's Metal buffers hold about 2 GB). It is
/// `mBencheb/ai-offline-photo-tools-sd15-inpaint-coreml` (unofficial; made with Apple's `ml-stable-diffusion` converter from
/// Runway's weights, CreativeML OpenRAIL-M, read 2026-11-27), mirrored on the maintainer's own S3 with every file pinned
/// (the licence text travels with the files: `LICENSE.txt`). Its UNet answers within 1 to 5 % of candle's 32-bit answer.
pub const SD15_COREML: ModelSpec = ModelSpec {
    id: lightcraft_diffuse::coreml::ID,
    label: "Stable Diffusion 1.5 Inpainting (Core ML)",
    purpose: "Generative Expand (Crop ▸ Expand): draws new detail at 512 pixels, run by this device's neural accelerator in a half of the download and almost none of the memory",
    files: SD15_COREML_FILES,
    mirrors_env: "LIGHTCRAFT_SD15_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "CreativeML OpenRAIL-M",
    licence_url: "https://huggingface.co/spaces/CompVis/stable-diffusion-license",
    credit: "Stable Diffusion Inpainting by Robin Rombach and Patrick Esser (Runway, CompVis LMU Munich, Stability AI); Core ML conversion by mBencheb",
    home_url: "https://huggingface.co/mBencheb/ai-offline-photo-tools-sd15-inpaint-coreml",
    diffusion: None,
    restricted: true,
};

/// Restormer's single-image defocus weights (Zamir et al., CVPR 2022; L1-trained on DPDD, no generative loss) converted to
/// Core ML (`tools/coreml/convert_deblur.py` in the native frontend's repository: 512 × 512, fp16, `image` in and `restored`
/// out): Deblur's "missed focus", which a frontend runs itself, on the GPU and CPU only (with every unit allowed Core ML's
/// answer is wrong, up to 35 levels of 255; on the GPU it matches the fp32 model). 0.92 s a tile on an M1 Max. It brightens
/// a tile by a few levels, so its answer needs a tone match. The weights' MIT licence travels with the files on the mirror
/// (`LICENSE.txt`).
pub const RESTORMER_DEFOCUS_COREML: ModelSpec = ModelSpec {
    id: "restormer-defocus-coreml",
    label: "Restormer defocus (Core ML)",
    purpose: "Deblur, missed focus: restores a slightly out-of-focus area on this device's graphics processor",
    files: &[
        pin("Manifest.json", 617, "1653b990fd2d533e3547def3ee0ba103452bc47248ccd5db3f0a04186b9088f9"),
        pin("model.mlmodel", 901_411, "af2f0ee695a6ad92fba832e0039c1fe347616732b8380d13ccf51da47d7b77b2"),
        pin("weight.bin", 52_283_968, "b66f2d95c7b40f5fd38f2d842c533e2681057ed1d1a095539d8cf07ec15ac9b1"),
    ],
    mirrors_env: "LIGHTCRAFT_RESTORMER_DEFOCUS_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "MIT License",
    licence_url: "https://github.com/swz30/Restormer/blob/main/LICENSE.md",
    credit: "Syed Waqas Zamir, Aditya Arora, Salman Khan, Munawar Hayat, Fahad Shahbaz Khan and Ming-Hsuan Yang",
    home_url: "https://github.com/swz30/Restormer",
    diffusion: None,
    restricted: false,
};

/// MLWNet's RealBlur-J weights, width 32 (Gao et al., CVPR 2024), converted likewise, its box means rewritten to stay in
/// half precision's range: Deblur's "camera shake", on the GPU and CPU. 0.16 s a tile on an M1 Max, the fp32 model's answer.
/// The code is MIT with parts of BasicSR (Apache-2.0); both texts travel with the files on the mirror (`LICENSE.txt`).
pub const MLWNET_REALBLURJ_COREML: ModelSpec = ModelSpec {
    id: "mlwnet-realblurj-coreml",
    label: "MLWNet RealBlur-J (Core ML)",
    purpose: "Deblur, camera shake: restores an area blurred by a small movement on this device's graphics processor",
    files: &[
        pin("Manifest.json", 617, "16e9191846afeaaba8b1ad2d925adfe9758a82781780b02790164ce7b011bc59"),
        pin("model.mlmodel", 1_170_853, "121f8b9e3cef2448e4723fc8a1f473af8b8f1ef2453dab8a89f56710d0ca30b8"),
        pin("weight.bin", 48_303_360, "fb43b137a1f4e3b93c94cf192732bcbccb6f252743733d5a20fb6d52f5e08098"),
    ],
    mirrors_env: "LIGHTCRAFT_MLWNET_REALBLURJ_COREML_MIRRORS",
    default_mirrors: &[],
    licence: "MIT License (parts Apache License 2.0)",
    licence_url: "https://github.com/thqiu0419/MLWNet/blob/master/LICENSE",
    credit: "Xin Gao, Tianheng Qiu, Xinyu Zhang, Hanlin Bai, Kang Liu, Xuan Huang, Hu Wei, Guoying Zhang and Huaping Liu",
    home_url: "https://github.com/thqiu0419/MLWNet",
    diffusion: None,
    restricted: false,
};

/// Models the engine downloads but never runs: a frontend runs them (Core ML) and lists them in its open options
/// (`hostModels`), with where to download them. Elsewhere they are not offered.
pub const HOST_RUN: &[&str] = &{
    let mut ids = [""; HOST_SPECS.len()];
    let mut i = 0;
    while i < ids.len() {
        ids[i] = HOST_SPECS[i].id;
        i += 1;
    }
    ids
};

/// The models of [`HOST_RUN`], known on every system: a frontend that runs one is told whether it is in place wherever
/// it runs. [`ALL`] lists them on Apple's systems, whose frontends run them.
pub const HOST_SPECS: &[&ModelSpec] = &[
    &DDCOLOR_TINY,
    &DDCOLOR_LARGE,
    &DDCOLOR_ARTISTIC,
    &MIGAN_COREML,
    &DEPTH_COREML,
    &DEPTH_LARGE_COREML,
    &NSFW_COREML,
    &NSFW_LARGE_COREML,
    &SIGLIP_IMAGE_COREML,
    &YUNET_COREML,
    &SFACE_COREML,
    &DMS46_COREML,
    &SD15_COREML,
    &RESTORMER_DEFOCUS_COREML,
    &MLWNET_REALBLURJ_COREML,
];

/// Every enhancement model, for listings (the GPU weights only where there is a GPU to run them: Apple's, as are the
/// Core ML conversions).
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub const ALL: &[&ModelSpec] = &[
    &NOMOS_SPAN_2X,
    &MIGAN,
    &LAMA,
    &DEPTH_SMALL,
    &DEPTH_BASE,
    &DEPTH_GPU,
    &SURFACE,
    &SD15,
    &KANDINSKY,
    &SDXL,
    &DDCOLOR_TINY,
    &DDCOLOR_LARGE,
    &DDCOLOR_ARTISTIC,
    &MIGAN_COREML,
    &DEPTH_COREML,
    &DEPTH_LARGE_COREML,
    &NSFW_COREML,
    &NSFW_LARGE_COREML,
    &SIGLIP_IMAGE_COREML,
    &YUNET_COREML,
    &SFACE_COREML,
    &DMS46_COREML,
    &SD15_COREML,
    &RESTORMER_DEFOCUS_COREML,
    &MLWNET_REALBLURJ_COREML,
];
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
pub const ALL: &[&ModelSpec] = &[&NOMOS_SPAN_2X, &MIGAN, &LAMA, &DEPTH_SMALL, &DEPTH_BASE, &SURFACE, &SD15, &KANDINSKY, &SDXL];

/// The enhancement model with this id.
pub fn find(id: &str) -> Option<&'static ModelSpec> {
    ALL.iter().copied().find(|m| m.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_folder_names_and_files_are_plain_names() {
        for (i, m) in ALL.iter().enumerate() {
            assert!(!m.id.is_empty() && m.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "{}", m.id);
            assert!(ALL[i + 1..].iter().all(|o| o.id != m.id), "duplicate id {}", m.id);
            assert!(!m.files.is_empty() || m.diffusion.is_some());
            for f in m.parts().iter().flat_map(|p| p.files.iter()) {
                assert!(!f.name.is_empty() && !f.name.contains(['/', '\\']) && f.name != "." && f.name != "..", "{}", f.name);
                // a pinned hash is 64 lower-case hex digits and comes with a pinned size
                if let Some(h) = f.sha256 {
                    assert!(h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{}", f.name);
                    assert!(f.size.is_some(), "{} pins a hash but no size", f.name);
                }
            }
        }
    }

    #[test]
    fn built_in_mirrors_are_https_and_every_model_is_described() {
        for m in ALL {
            assert!(m.default_mirrors.iter().all(|u| u.starts_with("https://") && !u.ends_with('/')), "{}", m.id);
            // (a model the frontend runs has no built-in location: the frontend names its own, `HOST_RUN`)
            assert!(
                m.parts().iter().all(|p| (!p.builtin.is_empty() || HOST_RUN.contains(&m.id))
                    && p.builtin.iter().all(|u| u.starts_with("https://") && !u.ends_with('/'))),
                "{}",
                m.id
            );
            assert!(
                !m.purpose.is_empty()
                    && !m.licence.is_empty()
                    && m.licence_url.starts_with("https://")
                    && m.home_url.starts_with("https://")
                    && !m.credit.is_empty(),
                "{}",
                m.id
            );
            assert_eq!(find(m.id).map(|f| f.id), Some(m.id));
        }
        assert!(find("nope").is_none());
    }

    #[test]
    fn lama_is_pinned_and_downloads_from_its_exporters_repository() {
        assert_eq!(LAMA.bytes(), 208_044_816);
        assert!(LAMA.default_mirrors.iter().all(|u| u.starts_with("https://huggingface.co/Carve/LaMa-ONNX/resolve/")));
        assert_eq!(find("lama").map(|m| m.files[0].name), Some("lama_fp32.onnx"));
    }

    #[test]
    fn diffusion_models_are_folders_with_their_own_locations() {
        let p = SD15.parts();
        assert_eq!(p.iter().map(|p| p.dir).collect::<Vec<_>>(), ["unet", "vae", "text_encoder", "tokenizer"]);
        assert_eq!(SD15.bytes(), lightcraft_diffuse::models::SD15.bytes());
        assert!(p[0].builtin[0].ends_with("/unet") && p[0].builtin[0].contains("stable-diffusion-v1-5/stable-diffusion-inpainting/resolve/"));
        // the user's mirror first, laid out as the repository is
        let m = SD15.part_mirrors(&p[1], &["https://mirror.example/sd".to_string()], true);
        assert_eq!(m[0], "https://mirror.example/sd/vae");
        assert_eq!(m.len(), 2);
        assert_eq!(SD15.part_mirrors(&p[1], &[], false), Vec::<String>::new());
        // the image encoder comes from Kandinsky's prior
        assert!(KANDINSKY.parts()[2].builtin[0].contains("kandinsky-2-2-prior"));
        const { assert!(SD15.restricted && SDXL.restricted && !KANDINSKY.restricted && !LAMA.restricted) };
        assert_eq!(LAMA.parts().len(), 1);
        assert_eq!(LAMA.part_mirrors(&LAMA.parts()[0], &["https://m.example".into()], true)[0], "https://m.example");
    }

    #[test]
    fn nomos_span_is_pinned_and_downloads_from_its_authors_repository() {
        assert_eq!(NOMOS_SPAN_2X.bytes(), 4_461_056);
        assert!(NOMOS_SPAN_2X.files.iter().all(|f| f.sha256.is_some()));
        assert!(!NOMOS_SPAN_2X.default_mirrors.is_empty());
        assert!(NOMOS_SPAN_2X.no_mirrors_message().contains(NOMOS_SPAN_2X.mirrors_env));
    }
}
