--[[
	Auto-connect for Studio instances launched by `evi dev`.

	Plugins can't see Studio's command line, so evi passes the handoff through
	the place file: before launching Studio it stamps a Workspace attribute with
	a random per-process token and the dev server's address. Only the Studio
	that loaded that exact place sees the token.

	The token alone isn't enough, because a second Studio could open the same
	file. So the plugin also sends a claim ID generated once per plugin load,
	and the server only ever accepts the first claim ID it sees. Reconnects
	from this plugin load reuse the same claim ID and keep working, while any
	other Studio instance is rejected.
]]

local HttpService = game:GetService("HttpService")

local Packages = script.Parent.Parent.Packages
local Http = require(Packages.Http)
local Log = require(Packages.Log)
local Promise = require(Packages.Promise)

local ATTRIBUTE = "__EviLaunch"
local PAYLOAD_VERSION = 1

-- The server is already listening before evi launches Studio, so retries only
-- cover transient failures such as WSL's localhost forwarding warming up.
local MAX_ATTEMPTS = 5
local RETRY_DELAY_SECONDS = 1

local CLAIM_ID = HttpService:GenerateGUID(false)

export type Ticket = {
	token: string,
	host: string,
	port: string,
}

local EviLaunch = {}

EviLaunch.ATTRIBUTE = ATTRIBUTE

local function decodeTicket(raw: unknown): Ticket?
	if type(raw) ~= "string" then
		return nil
	end

	local ok, payload = pcall(HttpService.JSONDecode, HttpService, raw)
	if not ok or type(payload) ~= "table" then
		Log.warn("Ignoring malformed evi launch stamp")
		return nil
	end

	if payload.version ~= PAYLOAD_VERSION then
		Log.warn(
			"Ignoring evi launch stamp with version {}, this plugin understands version {}. Run `evi plugin install` to update.",
			payload.version,
			PAYLOAD_VERSION
		)
		return nil
	end

	local token, host, port = payload.token, payload.host, payload.port
	if
		type(token) ~= "string"
		or #token == 0
		or type(host) ~= "string"
		or #host == 0
		or type(port) ~= "number"
		or port ~= math.floor(port)
		or port < 1
		or port > 65535
	then
		Log.warn("Ignoring evi launch stamp with invalid fields")
		return nil
	end

	return {
		token = token,
		host = host,
		port = tostring(port),
	}
end

--[[
	Reads the launch stamp and removes it from the place, so it isn't saved
	back to disk, copied into playtests, or published.
]]
function EviLaunch.take(): Ticket?
	local raw = workspace:GetAttribute(ATTRIBUTE)
	if raw == nil then
		return nil
	end

	workspace:SetAttribute(ATTRIBUTE, nil)
	return decodeTicket(raw)
end

--[[
	Calls `callback` if a launch stamp shows up within `timeoutSeconds`.
	Covers the case where the place finishes loading after the plugin starts.
	Returns a function that stops watching.
]]
function EviLaunch.watch(timeoutSeconds: number, callback: (Ticket) -> ()): () -> ()
	local connection
	local timeoutThread

	local function stop()
		if connection then
			connection:Disconnect()
			connection = nil
		end
		if timeoutThread and coroutine.running() ~= timeoutThread then
			task.cancel(timeoutThread)
		end
		timeoutThread = nil
	end

	connection = workspace:GetAttributeChangedSignal(ATTRIBUTE):Connect(function()
		local ticket = EviLaunch.take()
		if ticket then
			stop()
			callback(ticket)
		end
	end)
	timeoutThread = task.delay(timeoutSeconds, stop)

	return stop
end

local function isTransient(err): boolean
	return type(err) == "table" and (err.type == Http.Error.Kind.ConnectFailed or err.type == Http.Error.Kind.Timeout)
end

--[[
	Asks the dev server named in the ticket to bind this launch to this
	plugin load. Resolves when the server accepts, and rejects with a reason
	otherwise.
]]
function EviLaunch.claim(ticket: Ticket)
	local url = string.format("http://%s:%s/evi/launch/claim", ticket.host, ticket.port)
	local body = Http.msgpackEncode({
		token = ticket.token,
		claimId = CLAIM_ID,
	})

	local function attempt(attemptNumber: number)
		return Http.post(url, body)
			:andThen(function(response)
				local ok, decoded = pcall(response.msgpack, response)
				if not ok or type(decoded) ~= "table" then
					return Promise.reject("the server's launch claim response was not understood")
				end
				if decoded.ok ~= true then
					return Promise.reject(decoded.reason or "the dev server rejected this Studio instance")
				end
				return nil
			end)
			:catch(function(err)
				if isTransient(err) and attemptNumber < MAX_ATTEMPTS then
					Log.trace("evi launch claim attempt {} failed, retrying: {}", attemptNumber, tostring(err))
					return Promise.delay(RETRY_DELAY_SECONDS):andThen(function()
						return attempt(attemptNumber + 1)
					end)
				end
				return Promise.reject(tostring(err))
			end)
	end

	return attempt(1)
end

return EviLaunch
