# The metadata keys are read by RobineWakeDemoWeb.JsonLog, not by the text format.
# credo:disable-for-this-file Credo.Check.Warning.MissedMetadataKeyInLoggerConfig
defmodule RobineWakeDemoWeb.Traced do
  @moduledoc """
  `RobineWakeDemoWeb.Router` with one server span and one log line per request.

  Both are named by the route template, never by the path. Health probes and
  the streams held open on purpose are left out. The demo has no database and
  calls no other service, so these spans are all there is to trace.

  The child (`child_spec/1`) is started before serving: it silences
  `Plug.Logger`, whose lines carry raw paths.
  """

  @behaviour Plug

  require Logger
  require OpenTelemetry.Tracer, as: Tracer

  @router RobineWakeDemoWeb.Router
  @held_open ["/emulator/stream", "/emulator/audio/breathing.wav", "/api/v1/events"]
  @methods ~w(GET HEAD POST PUT PATCH DELETE OPTIONS)
  # The prefix `Plug.Router` keeps when the demo router hands over to the
  # product router through `match _`.
  @catch_all "/*_path"

  def child_spec(_opts),
    do: %{id: __MODULE__, start: {__MODULE__, :start_link, []}, restart: :temporary}

  def start_link do
    :ok = Logger.put_module_level(Plug.Logger, :warning)
    :ignore
  end

  @impl true
  def init(opts), do: @router.init(opts)

  @impl true
  def call(conn, opts) do
    if left_out?(conn), do: @router.call(conn, opts), else: traced(conn, opts)
  end

  defp left_out?(%{request_path: path}) when path in ["/health" | @held_open], do: true

  # The Kubernetes probes use the gate page, which visitors also open.
  defp left_out?(%{method: "GET", request_path: "/access"} = conn),
    do:
      Enum.any?(
        Plug.Conn.get_req_header(conn, "user-agent"),
        &String.starts_with?(&1, "kube-probe/")
      )

  defp left_out?(_conn), do: false

  defp traced(conn, opts) do
    # Continues the caller's trace (`traceparent`), if it sent one.
    token =
      :otel_ctx.attach(:otel_propagator_text_map.extract_to(:otel_ctx.new(), conn.req_headers))

    method = if conn.method in @methods, do: conn.method, else: "_OTHER"

    span =
      Tracer.start_span(method, %{kind: :server, attributes: %{"http.request.method": method}})

    Tracer.set_current_span(span)
    started = System.monotonic_time()

    try do
      @router.call(conn, opts)
    catch
      kind, reason ->
        {failed, status} = failure(conn, kind, reason, __STACKTRACE__)
        # The logger keeps the ids: Bandit's report of the crash, written by
        # this process next, belongs to the same trace.
        finish(method, failed, status, started)
        :otel_ctx.detach(token)
        :erlang.raise(kind, reason, __STACKTRACE__)
    else
      served ->
        finish(method, served, served.status, started)
        :otel_ctx.detach(token)
        Logger.metadata(otel_trace_id: nil, otel_span_id: nil, otel_trace_flags: nil)
        served
    end
  end

  defp finish(method, conn, status, started) do
    route = route(conn)
    name = "#{method} #{route}"

    duration_ms =
      System.convert_time_unit(System.monotonic_time() - started, :native, :millisecond)

    Tracer.update_name(name)
    Tracer.set_attributes(%{"http.route": route, "http.response.status_code": status})
    if status >= 500, do: Tracer.set_status(OpenTelemetry.status(:error, ""))

    Logger.log(if(status >= 500, do: :error, else: :info), "#{name} #{status}", [
      {:"http.method", method},
      {:"http.route", route},
      {:"http.status_code", status},
      {:duration_ms, duration_ms}
    ])

    Tracer.end_span()
  end

  # The template `Plug.Router` matched, the product router's when it got there.
  # Without one (static files, the access gate) the path is not repeated.
  defp route(%{private: %{plug_route: {template, _fun}}}) do
    case template |> String.replace_prefix(@catch_all, "") |> String.replace("//", "/") do
      rest when rest in ["", @catch_all] -> "/*"
      route -> route
    end
  end

  defp route(%{path_info: ["room" | _]}), do: "/room/*"
  defp route(_conn), do: "/*"

  # The router that raised hands over its conn, which knows the route.
  defp failure(_conn, :error, %Plug.Conn.WrapperError{} = wrapper, _stack),
    do: failure(wrapper.conn, wrapper.kind, wrapper.reason, wrapper.stack)

  defp failure(conn, kind, reason, stack),
    do: {conn, kind |> Exception.normalize(reason, stack) |> Plug.Exception.status()}
end
