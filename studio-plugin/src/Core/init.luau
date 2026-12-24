local Carbon = script:FindFirstAncestor("Carbon")
local RuntimeServices = require(Carbon.RuntimeServices)
local ChangeHistoryService = RuntimeServices.get("ChangeHistoryService") :: ChangeHistoryService
local HttpService = RuntimeServices.get("HttpService") :: HttpService

local Promise = require(Carbon.Packages.Promise)

local Client = require(Carbon.Client)
local Config = require(Carbon.Config)
local Dom = require(Carbon.Lib.Dom)
local Executor = require(Carbon.Executor)
local Log = require(Carbon.Log)
local TransientMetadata = require(Carbon.TransientMetadata)
local Types = require(Carbon.Types)
local StudioChangeTracker = require(Carbon.StudioChangeTracker)
local manifest = require(Carbon.manifest)
local QuickSave = require(Carbon.QuickSave)

local BoundedRetry = require(script.BoundedRetry)
local Error = require(script.Error)
local InitialReconciliation = require(script.InitialReconciliation)
local MappingReconciler = require(script.MappingReconciler)

local PROTOCOL_VERSION = 5

local Core = {
	Status = {
		Disconnected = 0,
		Connecting = 1,
		Connected = 2,
		Disconnecting = 3,
	},
}
Core.__index = Core

function Core.new(host: string?, port: number?, expectedWorktree: Types.Project?, reconciler: any?)
	local self = setmetatable({}, Core)
	self.project = nil
	self.status = Core.Status.Disconnected
	self.expectedWorktree = expectedWorktree
	self.client = Client.new(host or Config.HOST, port or Config:get("Port"))
	self.executor = Executor.new()
	self.reconciler = reconciler or MappingReconciler.new()
	self.tree = self.reconciler.tree
	self.studioChangeTracker = nil

	local managedWorkspace = expectedWorktree ~= nil and expectedWorktree.worktreeId ~= nil
	local serverStorage = game:FindFirstChildOfClass("ServerStorage")
	TransientMetadata.configure(
		managedWorkspace,
		if managedWorkspace then workspace:GetAttributes() else nil,
		serverStorage,
		if managedWorkspace and serverStorage then serverStorage:GetAttributes() else nil
	)
	if managedWorkspace then
		self.studioChangeTracker = StudioChangeTracker.new(
			ChangeHistoryService,
			HttpService,
			workspace,
			TransientMetadata.setTransportAttribute
		)
	end

	self.__prompt = function(_message: string, _changes: Types.Changes?, _tree: any): boolean
		return true
	end
	self.__ready = function(_project: Types.Project) end
	self.__sync = function(_kind: Types.MessageKind, _data: any) end
	return self
end

function Core:run(): Promise.Promise
	return Promise.new(function(_, reject)
		self.status = Core.Status.Connecting

		Log.trace("Fetching live reflection..")
		-- selene: allow(undefined_variable)
		local studioVersion = version()
		local reflection
		if self.expectedWorktree then
			local success, result = BoundedRetry.run(function()
				return self.client:fetchReflection(studioVersion):expect()
			end, function(delay)
				task.wait(delay)
			end)
			if not success then
				return reject(result)
			end
			reflection = result
		else
			reflection = self.client:fetchReflection(studioVersion):expect()
		end
		if
			type(reflection) ~= "table"
			or type(reflection.version) ~= "table"
			or type(reflection.apiDump) ~= "string"
		then
			return reject(Error.new(Error.Unknown, "Invalid reflection data received from server"))
		end
		local applySuccess, applyError = pcall(function()
			local result = Dom.applyReflection(reflection.version, reflection.apiDump)
			local skippedProperties = {}
			for propertyName, dataType in result.skippedProperties do
				table.insert(skippedProperties, `{propertyName} ({dataType})`)
			end
			table.sort(skippedProperties)
			if #skippedProperties > 0 then
				Log.debug(
					`Live reflection omitted {#skippedProperties} unsupported round-trippable properties: {table.concat(
						skippedProperties,
						", "
					)}`
				)
			end
		end)
		if not applySuccess then
			return reject(Error.new(Error.Unknown, `Failed to apply live reflection database: {tostring(applyError)}`))
		end

		local reflectedVersion = table.concat(reflection.version, ".")
		if reflectedVersion ~= studioVersion then
			-- Neighbouring releases differ by a few members, which the per-property
			-- reads and writes already tolerate, so connect instead of refusing.
			Log.warn(
				`Carbon could not read the API of Studio {studioVersion} and is using {reflectedVersion}.`,
				"Classes and properties added or changed in between may not sync."
			)
		end
		Log.trace("Fetching server details..")
		local project = self.client:fetchDetails():expect()
		self:__verifyProject(project):expect()
		self.project = project
		local managedReloadTransitionId = self.expectedWorktree and self.expectedWorktree.managedReloadTransitionId

		local trustedBuiltPlace = InitialReconciliation.isTrustedBuiltPlace(project, self.expectedWorktree)
		if not self.expectedWorktree then
			local confirmed = self.__prompt(
				`Attach this open Studio place to Carbon project "{project.name}"? Its current state will be captured before filesystem mappings are applied authoritatively.`,
				nil
			)
			if not confirmed then
				return reject(Error.new(Error.Terminated))
			end
		end

		Log.trace("Subscribing to the server queue..")
		self.client:subscribe():expect()
		local serverStorage = game:FindFirstChildOfClass("ServerStorage")
		TransientMetadata.claimMcpPlaceIdTransport(serverStorage, self.client.instanceId)
		if self.studioChangeTracker ~= nil then
			self.studioChangeTracker:start()
		end

		-- Carbon operates entirely through Studio's ordinary plugin surface. Capture
		-- uses a Studio quick save when serve can arm one, and otherwise waits for
		-- Studio's next auto-recovery file on the server side.
		if managedReloadTransitionId ~= nil then
			-- Reconcile the replacement mapping contract before capturing the
			-- snapshot that acknowledges the managed reload.
			Log.trace("Reconciling replacement filesystem mappings before managed reload acknowledgement..")
			local report = self:__reconcileMappings()
			self.tree = self.reconciler.tree
			Log.debug("Managed reload mapping reconciliation:", report.instances, "instances")

			local captureStatus =
				self.client:requestManifestCapture(nil, managedReloadTransitionId, self:__quickSaveTrigger()):expect()
			self:__advanceSourceGeneration(captureStatus.sourceGeneration)
			self.expectedWorktree.managedReloadTransitionId = nil
			project = self.client:fetchDetails():expect()
			self:__verifyProject(project):expect()
			self.project = project
		elseif trustedBuiltPlace then
			Log.trace("Binding generation-matched mapped source identities from the built hierarchy..")
			local report = self.reconciler:prime(self.client, self.project)
			self.tree = self.reconciler.tree
			Log.debug("Attached built mapping identities:", report.instances, "of", report.expected, "instances")
		else
			-- Preserve authored Studio state through a capture before the
			-- source-authoritative mapped projection can overwrite mapped nodes.
			Log.trace("Capturing the open Studio place before initial mapping reconciliation..")
			local captureStatus = self.client:requestManifestCapture(nil, nil, self:__quickSaveTrigger()):expect()
			self:__advanceSourceGeneration(captureStatus.sourceGeneration)
			project = self.client:fetchDetails():expect()
			self:__verifyProject(project):expect()
			self.project = project

			Log.trace("Reconciling frozen filesystem mappings into the captured open place..")
			local report = self:__reconcileMappings()
			self.tree = self.reconciler.tree
			Log.debug("Initial mapping reconciliation:", report.instances, "instances")
		end

		if self.status ~= Core.Status.Connecting then
			return reject(Error.new(Error.Terminated))
		end
		self:__commitManagedProjectName(project.name)
		self.status = Core.Status.Connected
		self.client:startAutomaticManifestCapture():expect()
		self.__ready(project)
		Log.trace("Starting filesystem sync loop..")
		return self:__startSyncLoop():expect()
	end)
end

function Core:stop()
	if self.status == Core.Status.Disconnected or self.status == Core.Status.Disconnecting then
		return
	end
	Log.trace("Stopping Carbon core..")
	self.status = Core.Status.Disconnecting
	if self.studioChangeTracker ~= nil then
		self.studioChangeTracker:stop()
	end
	if self.client.isSubscribed then
		task.spawn(function()
			self.client:unsubscribe():catch(function(err)
				Log.debug("Failed to unsubscribe from the server", err)
			end)
		end)
	end
end

function Core:onPrompt(callback: (message: string, changes: Types.Changes?, tree: any) -> boolean)
	self.__prompt = function(message, changes)
		if self.status == Core.Status.Disconnecting then
			return false
		end
		return callback(message, changes, self.tree)
	end
end

function Core:onReady(callback: (project: Types.Project) -> ())
	self.__ready = function(project)
		if self.status ~= Core.Status.Disconnecting then
			return callback(project)
		end
	end
end

function Core:onSync(callback: (kind: Types.MessageKind, data: any) -> ())
	self.__sync = function(kind, data)
		if self.status ~= Core.Status.Disconnecting then
			return callback(kind, data)
		end
	end
end

function Core:captureManifest(
	onStatus: ((status: Types.ManifestCaptureStatus) -> ())?
): Promise.TypedPromise<Types.ManifestCaptureStatus>
	if self.status ~= Core.Status.Connected then
		return Promise.reject(Error.new(Error.Terminated))
	end
	return self.client:requestManifestCapture(onStatus, nil, self:__quickSaveTrigger()):andThen(function(status)
		self:__advanceSourceGeneration(status.sourceGeneration)
		return self.client:fetchDetails():andThen(function(project)
			self:__verifyProject(project):expect()
			self.project = project
			self.__sync("SyncDetails", project)
			return status
		end)
	end)
end

-- Start the StudioTestService test whose Start Server action writes Studio's
-- save of this place. A failure is reported so serve stops waiting for it.
function Core:__triggerQuickSave(token: string)
	local studioTestService = RuntimeServices.get("StudioTestService")
	QuickSave.trigger(studioTestService, token, function(reason)
		Log.warn("Studio quick save unavailable; Carbon will use auto-recovery:", reason)
		self.client:reportQuickSaveFailure(token, reason):catch(function(err)
			Log.debug("Failed to report the Studio quick-save failure", err)
		end)
	end, {
		stopPlaytest = function()
			Log.info("Stopping the running playtest so Carbon can quick-save the place")
			local requested, err = self.client:requestPlaytestStop():await()
			return requested, if requested then nil else tostring(err)
		end,
	})
end

function Core:__quickSaveTrigger(): (token: string) -> ()
	return function(token)
		self:__triggerQuickSave(token)
	end
end

function Core:__reconcileMappings()
	local success, result = pcall(function()
		return self.reconciler:reconcile(self.client, self.project)
	end)
	if not success then
		error(result, 0)
	end
	if #result.warnings > 0 then
		-- The Studio console remains the immediate local diagnostic, while this
		-- authenticated report makes the same warning explicit in the owning
		-- `carbon serve` terminal and in terminal-based harnesses.
		self.client:reportWarnings(result.warnings):expect()
	end
	return result
end

function Core.wasExitGraceful(err: Error.Error)
	return err == Error.TooManyChanges or err == Error.Terminated or err.kind == "ConnectionClosed"
end

function Core:__verifyProject(project: Types.Project): Promise.Promise
	if project.protocolVersion ~= PROTOCOL_VERSION then
		local serverVersion = project.protocolVersion == nil and "missing" or project.protocolVersion
		return Promise.reject(Error.new(Error.ProtocolVersion, PROTOCOL_VERSION, serverVersion))
	end
	if type(project.mappedRootRefs) ~= "table" then
		return Promise.reject(Error.new(Error.WorktreeContract, "server omitted mapped filesystem roots"))
	end
	for _, id in project.mappedRootRefs do
		if typeof(id) ~= "buffer" then
			return Promise.reject(Error.new(Error.WorktreeContract, "server returned an invalid mapped root identity"))
		end
	end
	if project.version ~= manifest.package.version then
		return Promise.reject(Error.new(Error.Version, manifest.package.version, project.version))
	end
	if self.expectedWorktree then
		local expected = self.expectedWorktree
		if project.name ~= expected.name then
			return Promise.reject(Error.new(Error.WorktreeContract, `project {project.name} != {expected.name}`))
		end
		if project.worktreeId ~= expected.worktreeId then
			return Promise.reject(Error.new(Error.WorktreeContract, "worktree identity does not match"))
		end
		if project.sessionToken ~= expected.sessionToken then
			return Promise.reject(Error.new(Error.WorktreeContract, "session token does not match"))
		end
		if expected.sourceGeneration ~= nil and project.sourceGeneration ~= expected.sourceGeneration then
			return Promise.reject(
				Error.new(Error.WorktreeContract, "source generation does not match; rebuild the place")
			)
		end
		if
			expected.managedReloadTransitionId ~= nil
			and project.managedReloadTransitionId ~= expected.managedReloadTransitionId
		then
			return Promise.reject(Error.new(Error.WorktreeContract, "managed reload transition does not match"))
		end
	end
	return Promise.resolve()
end

function Core:__advanceSourceGeneration(sourceGeneration: string)
	assert(type(sourceGeneration) == "string" and sourceGeneration ~= "", "SyncChanges omitted sourceGeneration")
	if self.project then
		self.project.sourceGeneration = sourceGeneration
	end
	if not self.expectedWorktree then
		return
	end
	self.expectedWorktree.sourceGeneration = sourceGeneration
	if type(self.expectedWorktree.updateGeneration) == "function" then
		self.expectedWorktree.updateGeneration(sourceGeneration)
	elseif self.expectedWorktree.worktreeId ~= nil then
		TransientMetadata.setTransportAttribute(workspace, "__StudioWorktree_CarbonGeneration", sourceGeneration)
	end
end

function Core:__commitManagedProjectName(projectName: string)
	if not self.expectedWorktree then
		return
	end
	self.expectedWorktree.name = projectName
	TransientMetadata.setTransportAttribute(workspace, "__StudioWorktree_CarbonProject", projectName)
end

function Core:__startSyncLoop()
	return Promise.new(function(resolve, reject)
		while self.status == Core.Status.Connected do
			local message = self.client:read():expect() :: Types.Message?
			if not message then
				continue
			end
			local kind = next(message) :: Types.MessageKind
			local data = message[kind] :: any
			Log.trace("Received message:", kind)

			if kind == "SyncChanges" then
				-- The sparse server diff is a damage notification. Studio application
				-- always reconciles from fresh full source pages, so pre-existing drift
				-- cannot survive merely because the changed property was elsewhere.
				local report = self:__reconcileMappings()
				self.tree = self.reconciler.tree
				self:__advanceSourceGeneration(data.sourceGeneration)
				self.__sync(kind, report)
			elseif kind == "SyncDetails" then
				if type(data.sourceGeneration) == "string" and data.sourceGeneration ~= "" then
					self:__advanceSourceGeneration(data.sourceGeneration)
				end
				self:__verifyProject(data):expect()
				self.project = data
				self.__sync(kind, data)
			elseif kind == "RestartRequired" then
				self.status = Core.Status.Disconnecting
				return reject(Error.new(Error.RestartRequired, data.message))
			elseif kind == "ManagedReload" then
				local valid = type(data) == "table"
					and type(data.transitionId) == "string"
					and data.transitionId ~= ""
					and type(data.projectName) == "string"
					and data.projectName ~= ""
					and type(data.sourceGeneration) == "string"
					and data.sourceGeneration ~= ""
					and type(data.worktreeId) == "string"
					and type(data.sessionToken) == "string"
					and self.expectedWorktree ~= nil
					and self.expectedWorktree.worktreeId ~= nil
					and self.expectedWorktree.sessionToken ~= nil
					and data.worktreeId == self.expectedWorktree.worktreeId
					and data.sessionToken == self.expectedWorktree.sessionToken

				if valid then
					-- The old generation was captured before the transition. Trust
					-- the authenticated replacement generation so reconnect does not
					-- race a redundant pre-reconciliation capture against source sync.
					self.expectedWorktree.name = data.projectName
					self.expectedWorktree.sourceGeneration = data.sourceGeneration
					self.expectedWorktree.managedReloadTransitionId = data.transitionId
					self.status = Core.Status.Disconnecting
					return reject(Error.new(Error.ManagedReload, data.transitionId))
				else
					return reject(Error.new(Error.UnknownEvent, kind, data))
				end
			elseif kind == "StudioChangeProbe" then
				if
					type(data) ~= "table"
					or type(data.requestId) ~= "string"
					or data.requestId == ""
					or self.studioChangeTracker == nil
				then
					return reject(Error.new(Error.UnknownEvent, kind, data))
				end
				self.client
					:acknowledgeStudioChangeGeneration(data.requestId, self.studioChangeTracker:current())
					:expect()
			elseif kind == "StudioQuickSave" then
				if type(data) ~= "table" or type(data.token) ~= "string" or data.token == "" then
					return reject(Error.new(Error.UnknownEvent, kind, data))
				end
				self:__triggerQuickSave(data.token)
			elseif kind == "ExecuteCode" then
				self.executor:execute(data.code)
			elseif kind == "Disconnect" then
				return reject(Error.new(Error.Disconnected, data.message))
			else
				return reject(Error.new(Error.UnknownEvent, kind, data))
			end
		end
		resolve()
	end)
end

return Core
