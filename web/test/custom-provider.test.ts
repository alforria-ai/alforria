import { describe, expect, test } from "vitest"
import { contextSize, mergeDetected, modelsToSave, parseModelIds, slug } from "../src/views/custom-provider-form"

describe("slug", () => {
  test("lowercases and joins words with single hyphens", () => {
    expect(slug("My Gateway")).toBe("my-gateway")
    expect(slug("  Local   Ollama  ")).toBe("local-ollama")
    expect(slug("LM Studio (laptop)")).toBe("lm-studio-laptop")
    expect(slug("vLLM / GPU-box #2")).toBe("vllm-gpu-box-2")
  })

  test("drops leading and trailing separators, keeps digits", () => {
    expect(slug("--Ollama--")).toBe("ollama")
    expect(slug("8x H100")).toBe("8x-h100")
    expect(slug("_x_")).toBe("x")
  })

  test("non-ASCII letters separate, as the server's slug does", () => {
    expect(slug("Café Proxy")).toBe("caf-proxy")
    expect(slug("模型")).toBe("")
    expect(slug("")).toBe("")
  })
})

describe("parseModelIds", () => {
  test("comma or newline separated, trimmed, blanks and repeats dropped", () => {
    expect(parseModelIds("llama3.1:8b, qwen2.5-coder:7b\n\n  mistral \n,llama3.1:8b,")).toEqual([
      "llama3.1:8b",
      "qwen2.5-coder:7b",
      "mistral",
    ])
    expect(parseModelIds(" \n , ")).toEqual([])
  })

  test("slashes and colons stay part of the id", () => {
    expect(parseModelIds("accounts/fw/models/llama-v3p1-405b-instruct")).toEqual([
      "accounts/fw/models/llama-v3p1-405b-instruct",
    ])
  })
})

describe("contextSize", () => {
  test("thousands as k, millions as M", () => {
    expect(contextSize(512)).toBe("512")
    expect(contextSize(8192)).toBe("8k")
    expect(contextSize(131072)).toBe("131k")
    expect(contextSize(200000)).toBe("200k")
    expect(contextSize(999_600)).toBe("1M")
    expect(contextSize(1_048_576)).toBe("1M")
    expect(contextSize(2_097_152)).toBe("2.1M")
  })
})

describe("mergeDetected", () => {
  test("everything detected is checked, in the server's order", () => {
    const { models, checked } = mergeDetected([{ id: "b", context: 8192 }, { id: "a" }], [], new Set())
    expect(models).toEqual([{ id: "b", context: 8192 }, { id: "a" }])
    expect([...checked]).toEqual(["b", "a"])
  })

  test("saved models it no longer lists stay, as they were", () => {
    const saved = [{ id: "a", name: "Model A", context: 4096 }, { id: "gone", name: "Gone" }, { id: "off" }]
    const { models, checked } = mergeDetected([{ id: "a" }, { id: "new", context: 32768 }], saved, new Set(["gone"]))
    expect(models).toEqual([
      { id: "a", name: "Model A", context: 4096 },
      { id: "new", context: 32768 },
      { id: "gone", name: "Gone" },
      { id: "off" },
    ])
    // A model the server lists is checked again; leftovers keep their box.
    expect(checked).toEqual(new Set(["a", "new", "gone"]))
  })

  test("a repeated id lists once", () => {
    expect(mergeDetected([{ id: "a" }, { id: "a", context: 1 }], [], new Set()).models).toEqual([{ id: "a" }])
  })
})

describe("modelsToSave", () => {
  const listed = [{ id: "a", context: 8192 }, { id: "b" }]

  test("nothing detected and nothing typed lets the server list them", () => {
    expect(modelsToSave({ manual: false, typed: "", listed: [], checked: new Set() })).toEqual({})
  })

  test("the checked models, with what detection knows", () => {
    expect(modelsToSave({ manual: false, typed: "", listed, checked: new Set(["a"]) })).toEqual({
      models: [{ id: "a", context: 8192 }],
    })
  })

  test("a checklist with nothing checked saves nothing", () => {
    expect(modelsToSave({ manual: false, typed: "", listed, checked: new Set() }).error).toBeTruthy()
  })

  test("typed ids, carrying a detected model's context", () => {
    expect(modelsToSave({ manual: true, typed: "a\nc", listed, checked: new Set() })).toEqual({
      models: [{ id: "a", context: 8192 }, "c"],
    })
  })

  test("typing mode with nothing typed asks for ids", () => {
    expect(modelsToSave({ manual: true, typed: " , ", listed, checked: new Set(["a"]) }).error).toBeTruthy()
  })
})
