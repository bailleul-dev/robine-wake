# The metadata keys are read by RobineWakeDemoWeb.JsonLog, not by the text format.
# credo:disable-for-this-file Credo.Check.Warning.MissedMetadataKeyInLoggerConfig
defmodule RobineWakeDemoWeb.TracedTest do
  @moduledoc "One span and one correlated JSON line per request of the demo."
  use ExUnit.Case, async: false

  import Plug.Conn
  import Plug.Test

  require Record

  alias RobineWakeDemoWeb.{JsonLog, Traced}

  Record.defrecordp(
    :span,
    Record.extract(:span, from_lib: "opentelemetry/include/otel_span.hrl")
  )

  @trace "0af7651916cd43dd8448eb211c80319c"
  @parent "b7ad6b7169203331"

  # A `:logger` handler handing the formatted lines to the test.
  def log(event, %{config: %{test: test}}),
    do: send(test, {:line, event |> JsonLog.format(%{}) |> IO.iodata_to_binary()})

  setup do
    :ignore = Traced.start_link()
    :ok = :otel_simple_processor.set_exporter(:otel_exporter_pid, self())
    :ok = :logger.add_handler(__MODULE__, __MODULE__, %{config: %{test: self()}})
    :ok = Logger.put_module_level(Traced, :info)
    Application.put_env(:robine_wake, :demo_secret, "test-secret")
    Application.delete_env(:robine_wake, :demo_access_code)

    Application.put_env(
      :robine_wake,
      :demo_room_dir,
      Path.expand("../../../../hardware/robine_enclosure/soundbar/viewer", __DIR__)
    )

    on_exit(fn ->
      :logger.remove_handler(__MODULE__)
      Logger.delete_module_level(Traced)
      Application.delete_env(:robine_wake, :demo_access_code)
      Application.delete_env(:robine_wake, :demo_room_dir)
    end)
  end

  defp call(conn), do: Traced.call(conn, Traced.init([]))

  defp request_line do
    assert_receive {:line, line}
    assert String.ends_with?(line, "\n")
    decoded = Jason.decode!(line)
    if Map.has_key?(decoded, "http.route"), do: decoded, else: request_line()
  end

  defp exported_span do
    assert_receive {:span, exported}
    exported
  end

  test "continues the caller's trace and names the span and the line by the route" do
    response =
      conn(:delete, "/api/alarms/secret-looking-id?token=nope")
      |> put_req_header("traceparent", "00-#{@trace}-#{@parent}-01")
      |> put_req_header("x-csrf-token", "nope")
      |> call()

    exported = exported_span()
    assert span(exported, :name) == "DELETE /api/alarms/:id"
    assert span(exported, :kind) == :server
    assert span(exported, :trace_id) == String.to_integer(@trace, 16)
    assert span(exported, :parent_span_id) == String.to_integer(@parent, 16)

    line = request_line()
    assert line["message"] == "DELETE /api/alarms/:id #{response.status}"
    assert line["http.method"] == "DELETE"
    assert line["http.route"] == "/api/alarms/:id"
    assert line["http.status_code"] == response.status
    assert is_integer(line["duration_ms"])
    assert line["trace_id"] == @trace

    assert line["span_id"] ==
             exported
             |> span(:span_id)
             |> Integer.to_string(16)
             |> String.downcase()
             |> String.pad_leading(16, "0")

    refute Enum.any?(~w(status host service), &Map.has_key?(line, &1))
    refute inspect({line, exported}) =~ "secret-looking-id"
    assert Logger.metadata()[:otel_trace_id] == nil
  end

  test "never puts the path in a name" do
    for {path, route} <- [
          {"/demo", "/demo"},
          {"/", "/"},
          {"/?app", "/"},
          {"/matin", "/matin"},
          {"/emulator/audio/sounds/missing", "/emulator/audio/sounds/:id"},
          {"/room/live.js", "/room/*"},
          {"/favicon.ico", "/*"},
          {"/nothing/at/all", "/*"}
        ] do
      call(conn(:get, path))
      assert span(exported_span(), :name) == "GET #{route}"
      assert request_line()["trace_id"] =~ ~r/\A[0-9a-f]{32}\z/
    end
  end

  test "a request refused by the gate is traced without its path" do
    Application.put_env(:robine_wake, :demo_access_code, "open-sesame")
    assert call(conn(:get, "/api/state")).status == 401
    assert span(exported_span(), :name) == "GET /*"
  end

  test "a request that raises ends its span and keeps its ids for the crash report" do
    request =
      conn(:post, "/api/v1/command", "{not json")
      |> put_req_header("content-type", "application/json")

    assert_raise Plug.Conn.WrapperError, ~r/ParseError/, fn -> call(request) end

    exported = exported_span()
    assert span(exported, :name) == "POST /*"
    assert request_line()["http.status_code"] == 400
    assert Logger.metadata()[:otel_trace_id]
    Logger.metadata(otel_trace_id: nil, otel_span_id: nil, otel_trace_flags: nil)
  end

  test "leaves out the probes" do
    conn(:get, "/access") |> put_req_header("user-agent", "kube-probe/1.33") |> call()
    refute_receive {:span, _}, 100

    call(conn(:get, "/access"))
    assert span(exported_span(), :name) == "GET /access"
  end

  test "a line written outside a request carries no ids" do
    line =
      %{level: :warning, msg: {:string, "hello"}, meta: %{time: 0}}
      |> JsonLog.format(%{})
      |> IO.iodata_to_binary()
      |> Jason.decode!()

    assert line == %{
             "level" => "warning",
             "message" => "hello",
             "timestamp" => "1970-01-01T00:00:00.000000Z"
           }
  end
end
