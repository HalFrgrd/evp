# docker-bake.hcl

group "default" {
  targets = ["evp"]
}

variable "EXTRACT_LIBGHOSTTY_DEST" { default = "assets/libghostty" }

variable "REGISTRY" { default = "ghcr.io" }
variable "IMAGE_NAME" { default = "halfrgrd/evp" }
variable "IMAGE_TAG" { default = "latest" }
variable "IMAGE_EXTRA_TAG" { default = "" }

target "extract-libghostty" {
  context    = "."
  dockerfile = "ci/libghostty-pkgconfig.Dockerfile"
  output     = ["type=local,dest=${EXTRACT_LIBGHOSTTY_DEST}"]
}

variable "EXTRACT_EVP_DEST" { default = "ci/build" }

variable "VERGEN_GIT_SHA" { default = "" }
variable "VERGEN_GIT_BRANCH" { default = "" }
variable "VERGEN_GIT_COMMIT_DATE" { default = "" }
variable "VERGEN_GIT_DIRTY" { default = "" }

target "evp" {
  context    = "."
  dockerfile = "ci/evp_builder.Dockerfile"
  target     = "export"
  contexts = {
    libghostty = "target:extract-libghostty"
  }
  args = {
    VERGEN_GIT_SHA         = VERGEN_GIT_SHA
    VERGEN_GIT_BRANCH      = VERGEN_GIT_BRANCH
    VERGEN_GIT_COMMIT_DATE = VERGEN_GIT_COMMIT_DATE
    VERGEN_GIT_DIRTY       = VERGEN_GIT_DIRTY
  }
  output     = ["type=local,dest=${EXTRACT_EVP_DEST}"]
}

target "test" {
  context    = "."
  dockerfile = "ci/evp_builder.Dockerfile"
  target     = "tester"
  contexts = {
    libghostty = "target:extract-libghostty"
  }
  args = {
    VERGEN_GIT_SHA         = VERGEN_GIT_SHA
    VERGEN_GIT_BRANCH      = VERGEN_GIT_BRANCH
    VERGEN_GIT_COMMIT_DATE = VERGEN_GIT_COMMIT_DATE
    VERGEN_GIT_DIRTY       = VERGEN_GIT_DIRTY
  }
}

variable "EXTRACT_STRESS_TEST_DEST" { default = "stress_test-out" }

target "stress-test" {
  context    = "."
  dockerfile = "ci/stress_test.Dockerfile"
  contexts = {
    evp-binary      = "target:evp"
    stress-test-bin = "target:evp"
  }
  output = ["type=local,dest=${EXTRACT_STRESS_TEST_DEST}"]
}

group "examples" {
  targets = ["example"]
}

target "example-base" {
  context    = "."
  dockerfile = "ci/example.Dockerfile"
  contexts = {
    evp-binary = "target:evp"
  }
  args = {
    BUILDKIT_SANDBOX_HOSTNAME = "my-hostname"
  }
}

variable "EXTRACT_EXAMPLES_DEST" { default = "ci/examples" }

target "example" {
  name = "example-${item}"
  matrix = {
    item = [
      "char_spacing",
      "cols_rows",
      "colors",
      "embedded-font-demo",
      "evp_demo",
      "evp_record_demo",
      "floating_window",
      "hello",
      "keys",
      "kitty_graphics",
      "margin",
      "mouse",
      "mouse_small",
      "my_program_demo",
      "padding",
      "progress",
      "shell-tour",
      "test",
      "window_title",
    ]
  }
  inherits = ["example-base"]
  args     = { EXAMPLE_NAME = item }
  output   = ["type=local,dest=${EXTRACT_EXAMPLES_DEST}"]
}

target "demo" {
  context    = "."
  dockerfile = "Dockerfile"
  contexts = {
    evp-binary = "target:evp"
  }
  tags = compact([
    "${REGISTRY}/${IMAGE_NAME}:${IMAGE_TAG}",
    IMAGE_EXTRA_TAG != "" ? "${REGISTRY}/${IMAGE_NAME}:${IMAGE_EXTRA_TAG}" : ""
  ])
}

target "validate-demo" {
  context    = "."
  dockerfile = "ci/example_evp_use.Dockerfile"
  args = {
    BASE_IMAGE = "${REGISTRY}/${IMAGE_NAME}:${IMAGE_TAG}"
  }
  output = ["type=local,dest=ci/build/validation"]
}


