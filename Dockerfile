# Imagen única de la API y el worker. Bases por digest, herramientas y paquetes
# por versión, dependencias por Cargo.lock. Ver docs/decisiones/COMPILACION_DOCKER.md.
# El runtime parte de `scratch`: solo el binario, las tres bibliotecas que enlaza y los
# archivos de datos que usa.
ARG RUST_IMAGE=rust:1.99.1-slim-trixie@sha256:b8e062b1c3a80183df83d9ba187cadd2b5ab84bc78d453dbfeb2fccd5f982247
ARG ASSETS_IMAGE=debian:trixie-slim@sha256:f6b08b09a05725f9431502d3b5714f5c4576e82c1a84fa1debe0c24a7e0c3ec4

FROM ${RUST_IMAGE} AS chef
RUN --mount=type=cache,id=okf-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=okf-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    cargo install cargo-chef --version 0.1.78 --locked
WORKDIR /src

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates/okf-bundle ./crates/okf-bundle
# Miembro del workspace; la imagen del conversor no lo compila (-p okf-microservice).
COPY crates/okf-segmenter ./crates/okf-segmenter
COPY crates/okf-converter/Cargo.toml crates/okf-converter/build.rs ./crates/okf-converter/
COPY crates/okf-converter/src ./crates/okf-converter/src
COPY crates/okf-converter/migrations ./crates/okf-converter/migrations
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS dependencies
COPY --from=planner /src/recipe.json recipe.json
# target permanece en esta capa: la caché de CI exporta las dependencias compiladas.
# Los mounts conservan las descargas en el builder local, pero no se exportan a GHA.
RUN --mount=type=cache,id=okf-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=okf-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    cargo chef cook --release --locked --recipe-path recipe.json

FROM dependencies AS build
COPY Cargo.toml Cargo.lock ./
COPY crates/okf-bundle ./crates/okf-bundle
# Miembro del workspace; la imagen del conversor no lo compila (-p okf-microservice).
COPY crates/okf-segmenter ./crates/okf-segmenter
COPY crates/okf-converter/Cargo.toml crates/okf-converter/build.rs ./crates/okf-converter/
COPY crates/okf-converter/src ./crates/okf-converter/src
COPY crates/okf-converter/migrations ./crates/okf-converter/migrations
# La revisión afecta solo al ejecutable, nunca a la capa de dependencias.
ARG OKF_BUILD_COMMIT=unknown
ENV OKF_BUILD_COMMIT=$OKF_BUILD_COMMIT
RUN --mount=type=cache,id=okf-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=okf-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    cargo build --release --locked -p okf-microservice \
    && cp target/release/okf-microservice /okf-microservice

FROM ${ASSETS_IMAGE} AS assets
# Conserva las mismas fuentes y certificados del runtime anterior.
RUN apt-get update \
    && apt-get install -y --no-install-recommends fonts-dejavu-core=2.37-8 ca-certificates=20250419+deb13u1 \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 10001 -g 10001 /data

FROM ${ASSETS_IMAGE} AS ocr-models
# Modelos del OCR local (PaddleOCR en ONNX, Apache-2.0), fijados por revisión y SHA-256
# como en tools/ocr_models.sh; se usan solo con OKF_OCR_ENABLED=true. det-server.onnx es
# la detección de OKF_OCR_MODEL=server. La ficha del
# repositorio declara el origen y la licencia, cuyo texto acompaña a los modelos.
# Los permisos se fijan aquí: `ADD --chmod` los aplicaría también a los directorios
# padre que crea, y el UID 10001 no podría recorrerlos.
ARG OCR_MODELS=https://huggingface.co/monkt/paddleocr-onnx/resolve/7b02d0a30a07ba2b92ad1ff5a8941ae2c633de65
ADD --checksum=sha256:ee40e80071ba3a320d4efda75f3e22047a7d049e9bf7bcaaf9daea23fc21b935 \
    ${OCR_MODELS}/detection/v3/det.onnx /ocr/det.onnx
ADD --checksum=sha256:61824840edf6e74581898930b8091b1b2318f4b2705a2e8a40ad3de7ac480133 \
    ${OCR_MODELS}/detection/v5/det.onnx /ocr/det-server.onnx
ADD --checksum=sha256:614ffc2d6d3902d360fad7f1b0dd455ee45e877069d14c4e51a99dc4ef144409 \
    ${OCR_MODELS}/languages/latin/rec.onnx /ocr/rec.onnx
ADD --checksum=sha256:3c0a8a79b612653c25f765271714f71281e4e955962c153e272b7b8c1d2b13ff \
    ${OCR_MODELS}/languages/latin/dict.txt /ocr/dict.txt
ADD --checksum=sha256:783815b2d4127bbdf2847fac50d4dfa3b4ec58508324e43a7b41de66994f6611 \
    ${OCR_MODELS}/README.md /ocr/README.md
RUN cp /usr/share/common-licenses/Apache-2.0 /ocr/LICENSE \
    && chmod 755 /ocr && chmod 644 /ocr/*

FROM ${RUST_IMAGE} AS rootfs
# Las bibliotecas salen de la misma imagen que compila el binario, así que la glibc del
# runtime es exactamente la de la compilación. `ldd` lista lo que el ejecutable enlaza
# (libc, libm, libgcc_s y el cargador dinámico); `cp --parents -L` conserva cada ruta
# y resuelve los enlaces simbólicos.
COPY --from=build /okf-microservice /okf-microservice
RUN mkdir -p /rootfs/tmp /rootfs/etc \
    && chmod 1777 /rootfs/tmp \
    && printf 'hosts: files dns\n' > /rootfs/etc/nsswitch.conf \
    && ldd /okf-microservice \
        | awk '$2 == "=>" && $3 ~ /^\// { print $3 } $1 ~ /^\// { print $1 }' \
        | sort -u \
        | xargs cp --parents -L -t /rootfs

FROM dependencies AS build-segmenter
COPY Cargo.toml Cargo.lock ./
COPY crates/okf-bundle ./crates/okf-bundle
COPY crates/okf-segmenter ./crates/okf-segmenter
COPY crates/okf-converter/Cargo.toml crates/okf-converter/build.rs ./crates/okf-converter/
COPY crates/okf-converter/src ./crates/okf-converter/src
COPY crates/okf-converter/migrations ./crates/okf-converter/migrations
# El esquema del perfil y el vocabulario cl100k_base van dentro del ejecutable.
COPY docs/especificacion/perfil-1.28.0.schema.json ./docs/especificacion/perfil-1.28.0.schema.json
RUN --mount=type=cache,id=okf-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=okf-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    cargo build --release --locked -p okf-segmenter \
    && cp target/release/okf-segmenter /okf-segmenter

FROM ${RUST_IMAGE} AS rootfs-segmenter
# Mismo criterio que la etapa rootfs del conversor; /work es el área temporal de las
# peticiones, propiedad del UID 10001.
COPY --from=build-segmenter /okf-segmenter /okf-segmenter
RUN mkdir -p /rootfs/tmp /rootfs/work \
    && chmod 1777 /rootfs/tmp \
    && chown 10001:10001 /rootfs/work && chmod 700 /rootfs/work \
    && ldd /okf-segmenter \
        | awk '$2 == "=>" && $3 ~ /^\// { print $3 } $1 ~ /^\// { print $1 }' \
        | sort -u \
        | xargs cp --parents -L -t /rootfs

# Imagen del segmentador (plan 5, SEG7): `docker build --target segmenter`. Sin red de
# salida, base de datos ni modelos; cada petición corre en un hijo aislado.
FROM scratch AS segmenter
WORKDIR /
COPY --from=rootfs-segmenter /rootfs /
COPY --from=build-segmenter /okf-segmenter /usr/local/bin/okf-segmenter
ENV OKF_SEG_ADDR=0.0.0.0:8090 \
    OKF_SEG_WORK_DIR=/work
USER 10001:10001
EXPOSE 8090
ENTRYPOINT ["/usr/local/bin/okf-segmenter"]
CMD ["serve"]

# Imagen del conversor: la etapa final, la que se construye sin --target.
FROM scratch AS runtime
# Sin passwd ni shell: el proceso usa el UID 10001 numérico. /tmp y nsswitch.conf vienen
# de la etapa rootfs; un directorio de trabajo accesible permite buscar el .env opcional.
WORKDIR /
COPY --from=rootfs /rootfs /
# El renderizado PPTX lee solo OKF_FONT_PATH (una fuente); se conserva el aviso de licencia.
COPY --from=assets /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf
COPY --from=assets /usr/share/doc/fonts-dejavu-core /usr/share/doc/fonts-dejavu-core
COPY --from=assets /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=assets --chown=10001:10001 /data /data
COPY --from=ocr-models /ocr /usr/local/share/okf/ocr
COPY --from=build /okf-microservice /usr/local/bin/okf-microservice
ENV OKF_DATA_DIR=/data \
    OKF_FONT_PATH=/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf \
    OKF_OCR_MODELS_DIR=/usr/local/share/okf/ocr
USER 10001:10001
VOLUME /data
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/okf-microservice"]
CMD ["api", "--bind", "0.0.0.0:8080"]
