-- The Projects connected to Agents, each with the Organization it belongs to: the backend
-- writes a Project's events as the Application's installation in that Organization.
CREATE TABLE tenants (
    project_id text PRIMARY KEY,
    organization_id text NOT NULL,
    connected_by text NOT NULL,
    connected_at timestamptz NOT NULL DEFAULT now()
);
